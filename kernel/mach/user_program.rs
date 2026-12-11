//! Separately compiled userspace images, produced by build.rs.

pub const DEMO: u64 = 0;
pub const SILVERD: u64 = 1;
pub const SCOUT: u64 = 2;
pub const HOWL: u64 = 3;
pub const HOWLER: u64 = 4;
pub const LS: u64 = 5;
pub const CAT: u64 = 6;
pub const ECHO: u64 = 7;
pub const SAY: u64 = 8;
pub const SL: u64 = 9;
pub const NET_DRIVER: u64 = 12;
pub const NET_SERVER: u64 = 13;
pub const BIGDIR: u64 = 17;
pub const BIGFILE: u64 = 18;
pub const UTILS: u64 = 19;
/// Wolfser: the network browser that draws into the host-shared ivshmem surface.
pub const WOLFSER: u64 = 20;
/// Native security regression probe (M2 capability gates). No initial rights:
/// the shell grants CAP_MMIO for the run, and the probe grants it down to the
/// owner/attacker children it spawns.
pub const SECPROBE: u64 = 21;
/// Android personality skeleton: the EL0 service manager.
pub const ANDROID_INIT: u64 = 22;
/// Android personality skeleton: the echo service used by the smoke test.
pub const ANDROID_ECHO: u64 = 23;
/// Android personality skeleton: phase-1 smoke test client.
pub const ANDROID_PROBE: u64 = 24;
/// EL0 binder broker: runs the uapi codec and the AOSP context manager.
pub const BINDERD: u64 = 25;
/// EL0 power/energy and memory-pressure policy daemon.
pub const DRAGON: u64 = 26;
/// EL0 battery chemistry, thermal model and charger relay.
pub const CHIMERA: u64 = 27;

/// Sentinel program ID for tasks spawned from a dynamically loaded ELF (the
/// `run <path>` path). Distinct from `u64::MAX`, which marks kernel tasks.
pub const PROGRAM_DYNAMIC: u64 = u64::MAX - 1;

#[cfg(feature = "demo-tasks")]
static DEMO_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/silver_userspace.elf"));
static SILVERD_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/silverd.elf"));
static SCOUT_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scout.elf"));
static HOWL_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/silvershell.elf"));
static HOWLER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/uart_driver.elf"));
static LS_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ls.elf"));
static CAT_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cat.elf"));
static ECHO_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/echo.elf"));
static SAY_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/say.elf"));
static SL_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sl.elf"));
static NET_DRIVER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/net_driver.elf"));
static NET_SERVER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/net_server.elf"));
static UTILS_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/utils.elf"));
/// The fog image is console-only and its relocation proof has a 3.5 MiB
/// source/destination gap. The litehtml-linked browser is ~3 MB, so embedding
/// it would make the relocated image overlap its own source. QEMU builds
/// still carry it.
#[cfg(not(feature = "fog"))]
static WOLFSER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wolfser.elf"));
static SECPROBE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/secprobe.elf"));
#[cfg(feature = "android-personality")]
static ANDROID_INIT_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/android_init.elf"));
#[cfg(feature = "android-personality")]
static ANDROID_ECHO_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/android_echo.elf"));
#[cfg(feature = "android-personality")]
static ANDROID_PROBE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/android_probe.elf"));
#[cfg(feature = "android-personality")]
static BINDERD_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/binderd.elf"));
static DRAGON_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dragon.elf"));
static CHIMERA_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/chimera.elf"));
static BIGDIR_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bigdir.elf"));
static BIGFILE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bigfile.elf"));

/// Selects an executable for spawn. Unknown program IDs are rejected.
pub fn image(program: u64) -> Option<&'static [u8]> {
    match program {
        #[cfg(feature = "demo-tasks")]
        DEMO => Some(DEMO_ELF),
        SILVERD => Some(SILVERD_ELF),
        SCOUT => Some(SCOUT_ELF),
        HOWL => Some(HOWL_ELF),
        HOWLER => Some(HOWLER_ELF),
        LS => Some(LS_ELF),
        CAT => Some(CAT_ELF),
        ECHO => Some(ECHO_ELF),
        SAY => Some(SAY_ELF),
        SL => Some(SL_ELF),
        NET_DRIVER => Some(NET_DRIVER_ELF),
        NET_SERVER => Some(NET_SERVER_ELF),
        UTILS => Some(UTILS_ELF),
        #[cfg(not(feature = "fog"))]
        WOLFSER => Some(WOLFSER_ELF),
        SECPROBE => Some(SECPROBE_ELF),
        #[cfg(feature = "android-personality")]
        ANDROID_INIT => Some(ANDROID_INIT_ELF),
        #[cfg(feature = "android-personality")]
        ANDROID_ECHO => Some(ANDROID_ECHO_ELF),
        #[cfg(feature = "android-personality")]
        ANDROID_PROBE => Some(ANDROID_PROBE_ELF),
        #[cfg(feature = "android-personality")]
        BINDERD => Some(BINDERD_ELF),
        DRAGON => Some(DRAGON_ELF),
        CHIMERA => Some(CHIMERA_ELF),
        BIGDIR => Some(BIGDIR_ELF),
        BIGFILE => Some(BIGFILE_ELF),
        _ => None,
    }
}
