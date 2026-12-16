//! Minimal synthetic procfs.
//!
//! OpenRC's sysinit reads a handful of `/proc` files (`cmdline`,
//! `filesystems`, `devices`, `mounts`, `modules`) and service scripts probe
//! `/proc/<pid>` for liveness. There is no procfs backend in the kernel, so
//! the Linux ABI answers exactly those names from a static table, the same way
//! [`crate::sysfs`] answers libdrm.
//!
//! This is deliberately not a real procfs: values are static, nothing is
//! writable, and per-process content describes the init process only.

pub enum Node {
    File(&'static [u8]),
    Dir(&'static [&'static str]),
    Symlink(&'static str),
}

const CMDLINE: &[u8] = b"console=ttyAMA0,115200 root=/dev/vda rw init=/sbin/init\0";
const VERSION: &[u8] =
    b"Linux version 6.6.0-werewolf (silver@werewolf) (rustc) #1 SMP PREEMPT aarch64\n";
const UPTIME: &[u8] = b"0.00 0.00\n";
const LOADAVG: &[u8] = b"0.00 0.00 0.00 1/1 1\n";
const FILESYSTEMS: &[u8] =
    b"nodev\tsysfs\nnodev\tproc\nnodev\ttmpfs\nnodev\tdevtmpfs\nnodev\tsfs\n\text4\n";
const MOUNTS: &[u8] = b"rootfs / rootfs rw 0 0\n\
sfs /sfs sfs rw 0 0\n\
proc /proc proc rw 0 0\n\
sysfs /sys sysfs rw 0 0\n\
devtmpfs /dev devtmpfs rw 0 0\n\
tmpfs /run tmpfs rw 0 0\n";
const MOUNTINFO: &[u8] = b"21 1 0:1 / / rw,relatime - rootfs rootfs rw\n\
22 21 0:2 / /sfs rw,relatime - sfs sfs rw\n\
23 21 0:3 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n\
24 21 0:4 / /sys rw,nosuid,nodev,noexec,relatime - sysfs sysfs rw\n\
25 21 0:5 / /dev rw,nosuid,relatime - devtmpfs devtmpfs rw\n\
26 21 0:6 / /run rw,nosuid,nodev,relatime - tmpfs tmpfs rw\n";
const DEVICES: &[u8] = b"Character devices:\n\
  1 mem\n\
  5 /dev/tty\n\
  5 /dev/console\n\
  5 /dev/ptmx\n\
  1 /dev/null\n\
  1 /dev/zero\n\
  1 /dev/random\n\
  1 /dev/urandom\n\
226 drm\n";
const MEMINFO: &[u8] = b"MemTotal:        1024000 kB\n\
MemFree:          512000 kB\n\
MemAvailable:     768000 kB\n\
Buffers:               0 kB\n\
Cached:                0 kB\n\
SwapTotal:             0 kB\n\
SwapFree:              0 kB\n";
const CGROUPS: &[u8] = b"#subsys_name\thierarchy\tnum_cgroups\tenabled\n";
const MODULES: &[u8] = b"";
const STAT: &[u8] = b"cpu  0 0 0 0 0 0 0 0 0 0\nctxt 0\nbtime 0\nprocesses 0\n";
const STATUS: &[u8] = b"Name:\tinit\n\
Umask:\t0022\n\
State:\tS (sleeping)\n\
Tgid:\t1\n\
Pid:\t1\n\
PPid:\t0\n\
Uid:\t0\t0\t0\t0\n\
Gid:\t0\t0\t0\t0\n\
Threads:\t1\n";
const SELF_CMDLINE: &[u8] = b"/sbin/init\0";
const SELF_COMM: &[u8] = b"init\n";
const HOTPLUG: &[u8] = b"/sbin/mdev\n";
// The session environment gio launches services with (NUL-separated, like
// a real environ block).
const SELF_ENVIRON: &[u8] = b"HOME=/root\0PATH=/usr/bin:/bin\0XDG_RUNTIME_DIR=/tmp\0\0";
// llvmpipe reads /proc/cpuinfo for the core count ("Can't read /proc/cpuinfo:
// Permission denied" in the Mesa log).
const CPUINFO: &[u8] = b"processor\t: 0\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 1\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 2\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 3\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 4\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 5\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 6\n\
model name\t: QEMU virt cortex-a72\n\
processor\t: 7\n\
model name\t: QEMU virt cortex-a72\n";
const OSRELEASE: &[u8] = b"6.12.0-silver\n";
// The Dart VM reads /proc/self/maps at startup; without the node the open
// falls through to the VFS and fails with EACCES, which kills deniald before
// its logging is even up. A minimal, plausibly-shaped map is enough.
const SELF_MAPS: &[u8] = b"00400000-00401000 r-xp 00000000 00:00 0   /usr/bin/deniald\n\
00401000-00402000 rw-p 00000000 00:00 0   [heap]\n\
f0001000-f0041000 rw-p 00000000 00:00 0   [stack]\n";

// Compressed kernel configuration for gzopen() consumers such as
// android::kernelconfigs::LoadKernelConfigs (Debug.isVmapStack) and libvintf.
// Without /proc/config.gz, Debug.isVmapStack logs CHECK(result == OK) at FATAL
// while ActivityManagerProcLock is held; ART's abort dump then deadlocks
// waiting for the main thread that is blocked on that same lock.
const KERNEL_CONFIG_GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0x75, 0xc9, 0x3d, 0x0e, 0x80, 0x30,
    0x08, 0x40, 0xe1, 0xdd, 0xf3, 0x34, 0xdd, 0x1c, 0x28, 0xfd, 0x09, 0x31, 0xb4, 0x84, 0x56, 0x57,
    0xce, 0xe1, 0xed, 0x8d, 0x71, 0x60, 0x72, 0xfc, 0xde, 0xc3, 0xd1, 0x2b, 0x35, 0x03, 0xe5, 0x18,
    0xf6, 0x7b, 0xc3, 0x8f, 0x31, 0x24, 0x5a, 0xce, 0xc9, 0xe2, 0xb8, 0x18, 0xc4, 0xe6, 0x02, 0x3c,
    0xbc, 0x41, 0xcf, 0x3a, 0x28, 0x5b, 0xa2, 0x9e, 0x8b, 0x1a, 0x09, 0xfe, 0xbd, 0x3a, 0xfd, 0x70,
    0x61, 0x6c, 0x4e, 0x6c, 0x3a, 0x4e, 0x79, 0xff, 0x03, 0x07, 0x74, 0x26, 0x6f, 0x95, 0x00, 0x00,
    0x00,
];

const ROOT: &[&str] = &[
    "cmdline",
    "config.gz",
    "filesystems",
    "mounts",
    "version",
    "uptime",
    "loadavg",
    "devices",
    "meminfo",
    "cgroups",
    "modules",
    "stat",
    "self",
    "1",
    "sys",
];
const PROCESS: &[&str] = &[
    "cmdline",
    "comm",
    "status",
    "fd",
    "mountinfo",
    "mounts",
    "maps",
    "exe",
];
const FD: &[&str] = &["0", "1", "2"];
const SYS: &[&str] = &["kernel"];
const SYS_KERNEL: &[&str] = &["hotplug"];

fn process_file(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "cmdline" => SELF_CMDLINE,
        "comm" => SELF_COMM,
        "status" => STATUS,
        "mountinfo" => MOUNTINFO,
        "mounts" => MOUNTS,
        "maps" => SELF_MAPS,
        "environ" => SELF_ENVIRON,
        _ => return None,
    })
}

/// Resolves an absolute path inside the synthetic tree.
pub fn lookup(path: &str) -> Option<Node> {
    let rest = path.strip_prefix("/proc")?;
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let head = match parts.next() {
        None => return Some(Node::Dir(ROOT)),
        Some(head) => head,
    };
    let second = parts.next();
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }
    match (head, second, third) {
        (
            name @ ("cmdline" | "filesystems" | "mounts" | "version" | "uptime" | "loadavg"
            | "devices" | "meminfo" | "cgroups" | "modules" | "stat"),
            None,
            None,
        ) => {
            let data = match name {
                "cmdline" => CMDLINE,
                "filesystems" => FILESYSTEMS,
                "mounts" => MOUNTS,
                "version" => VERSION,
                "uptime" => UPTIME,
                "loadavg" => LOADAVG,
                "devices" => DEVICES,
                "meminfo" => MEMINFO,
                "cgroups" => CGROUPS,
                "modules" => MODULES,
                _ => STAT,
            };
            Some(Node::File(data))
        }
        ("config.gz", None, None) => Some(Node::File(KERNEL_CONFIG_GZ)),
        ("self" | "1", None, None) => Some(Node::Dir(PROCESS)),
        // `fd` is a synthetic directory; it must be matched before the
        // generic process-file arm, which otherwise swallows it and makes
        // /proc/self/fd (and every /proc/self/fd/N link) unreachable.
        ("self" | "1", Some("fd"), None) => Some(Node::Dir(FD)),
        ("self" | "1", Some("fd"), Some(name)) => match name {
            "0" | "1" | "2" => Some(Node::Symlink("/dev/console")),
            _ => None,
        },
        ("self" | "1", Some(name), None) => process_file(name).map(Node::File),
        ("cpuinfo", None, None) => Some(Node::File(CPUINFO)),
        ("sys", None, None) => Some(Node::Dir(SYS)),
        ("sys", Some("kernel"), None) => Some(Node::Dir(SYS_KERNEL)),
        ("sys", Some("kernel"), Some("hotplug")) => Some(Node::File(HOTPLUG)),
        ("sys", Some("kernel"), Some("osrelease")) => Some(Node::File(OSRELEASE)),
        _ => None,
    }
}

/// Directory listing for `getdents64`, if `path` is a synthetic directory.
pub fn entries(path: &str) -> Option<&'static [&'static str]> {
    match lookup(path)? {
        Node::Dir(names) => Some(names),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_fd_is_a_directory_not_a_process_file() {
        assert!(matches!(lookup("/proc/self/fd"), Some(Node::Dir(fd)) if fd == FD));
        assert!(matches!(lookup("/proc/1/fd"), Some(Node::Dir(fd)) if fd == FD));
    }

    #[test]
    fn self_fd_entries_are_console_symlinks() {
        assert!(matches!(
            lookup("/proc/self/fd/0"),
            Some(Node::Symlink("/dev/console"))
        ));
        assert!(matches!(
            lookup("/proc/self/fd/2"),
            Some(Node::Symlink("/dev/console"))
        ));
        assert!(lookup("/proc/self/fd/9").is_none());
    }

    #[test]
    fn generic_process_files_still_resolve() {
        assert!(matches!(lookup("/proc/self/maps"), Some(Node::File(_))));
        assert!(matches!(lookup("/proc/self/status"), Some(Node::File(_))));
        assert!(lookup("/proc/self/not-a-file").is_none());
    }
}
