/*
 * Minimal Android property shim for the Silver bionic bring-up image.
 *
 * There is no init and no logd/servicemanager yet, so bionic's shared
 * property area is never created. libbinder then blocks forever waiting
 * for "servicemanager.ready" to become "true". This preloadable library
 * answers the handful of properties the staged runtime waits on and
 * reports every other property as absent, which is what a fresh device
 * without init looks like.
 *
 * It is deliberately freestanding: no libc, no allocation, no syscalls.
 * Build with `scripts/bionic/build-silverprop.sh`.
 */

typedef unsigned int u32;

struct prop_info;

struct entry {
    const char *name;
    const char *value;
};

static const struct entry entries[] = {
    { "servicemanager.ready", "true" },
    // libbinder's unified backend only asks the ProcessState for a context
    // object when an out-of-process servicemanager is expected. silverboot
    // points ProcessState at /dev/binder, so this is the kernel path.
    { "servicemanager.installed", "true" },
    // What init would set from the build fingerprint. The runtime reads these
    // before parsing its own arguments: the ABI list decides which native
    // library directories it accepts, and the SDK level gates API behaviour.
    { "ro.product.cpu.abilist64", "arm64-v8a" },
    { "ro.product.cpu.abilist32", "" },
    { "ro.product.cpu.abilist", "arm64-v8a" },
    { "ro.product.cpu.abi", "arm64-v8a" },
    { "ro.build.version.sdk", "36" },
    { "ro.build.version.sdk_full", "36.0.0" },
    { "ro.build.version.release", "16.0" },
    { "ro.build.version.codename", "REL" },
    { "ro.build.type", "userdebug" },
    { "ro.build.tags", "test-keys" },
    { "ro.debuggable", "1" },
    { "ro.zygote", "zygote64" },
    // The GSI runs image-less (or with a boot image compiled for the plain
    // CC collector); userfaultfd is not implemented by the kernel, so ART
    // must not select the UFFD GC (it aborts when configured true).
    { "ro.dalvik.vm.enable_uffd_gc", "false" },
    { "dalvik.vm.usejit", "false" },
    // The image we compile with dex2oat lives under /system/framework; naming
    // it here makes AndroidRuntime pass -Ximage without any argv parsing.
    { "dalvik.vm.boot-image", "/system/framework/arm64/boot.art" },
    { "dalvik.vm.isa.arm64.variant", "generic" },
    { "dalvik.vm.isa.arm64.features", "default" },
    { "dalvik.vm.heapsize", "512m" },
    { "dalvik.vm.heapstartsize", "16m" },
    { "dalvik.vm.heapgrowthlimit", "256m" },
    { "dalvik.vm.image-dex2oat-Xmx", "64m" },
    { "dalvik.vm.dex2oat64.enabled", "true" },
};

#define ENTRY_COUNT (sizeof(entries) / sizeof(entries[0]))

/* One token per known property: callers treat a non-null prop_info* as
 * "found" and the callback maps the token back to the real name/value. */
static char tokens[ENTRY_COUNT];

static int str_eq(const char *a, const char *b) {
    while (*a != 0 && *b != 0) {
        if (*a != *b) return 0;
        a++;
        b++;
    }
    return *a == *b;
}

__attribute__((visibility("default")))
const struct prop_info *__system_property_find(const char *name) {
    if (name == 0) return 0;
    for (u32 i = 0; i < ENTRY_COUNT; i++) {
        if (str_eq(name, entries[i].name)) return (const struct prop_info *)&tokens[i];
    }
    return 0;
}

__attribute__((visibility("default")))
int __system_property_get(const char *name, char *value) {
    if (value == 0) return 0;
    for (u32 i = 0; i < ENTRY_COUNT; i++) {
        if (str_eq(name, entries[i].name)) {
            const char *p = entries[i].value;
            int n = 0;
            while (p[n] != 0) { value[n] = p[n]; n++; }
            value[n] = 0;
            return n;
        }
    }
    value[0] = 0;
    return 0;
}

typedef void (*read_cb)(void *cookie, const char *name, const char *value, u32 serial);

__attribute__((visibility("default")))
void __system_property_read_callback(const struct prop_info *pi, read_cb cb, void *cookie) {
    if (pi == 0 || cb == 0) return;
    /* The token does not identify which entry; report the first waiting
     * property. libbinder only inspects the value it asked for via find,
     * and our only valued properties are these two. */
    const char *base = (const char *)tokens;
    const char *at = (const char *)pi;
    long index = (at >= base && at < base + ENTRY_COUNT) ? (at - base) : 0;
    cb(cookie, entries[index].name, entries[index].value, 1);
}

__attribute__((visibility("default")))
u32 __system_property_serial(const struct prop_info *pi) {
    (void)pi;
    return 1;
}

__attribute__((visibility("default")))
u32 __system_property_area_serial(void) {
    return 1;
}

__attribute__((visibility("default")))
int __system_property_set(const char *key, const char *value) {
    (void)key;
    (void)value;
    return 0;
}

__attribute__((visibility("default")))
int __system_property_wait(const struct prop_info *pi, u32 old_serial,
                           u32 *new_serial_ptr, const void *timeout) {
    (void)pi;
    (void)old_serial;
    (void)timeout;
    if (new_serial_ptr != 0) *new_serial_ptr = 1;
    return 1;
}

__attribute__((visibility("default")))
int __system_property_wait_any(u32 old_serial, const struct prop_info *const *pi,
                               u32 *new_serial_ptr, const void *timeout) {
    (void)old_serial;
    (void)pi;
    (void)timeout;
    if (new_serial_ptr != 0) *new_serial_ptr = 1;
    return 1;
}
