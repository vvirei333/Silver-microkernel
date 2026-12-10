/*
 * Force libbinder onto the kernel binder transport.
 *
 * This GSI's libbinder defaults ProcessState to the Android 16 RPC
 * servicemanager at /dev/socket/rpc_servicemanager. There is no init and no
 * RPC servicemanager in the bring-up image, so defaultServiceManager() waits
 * forever. Initialising ProcessState with /dev/binder before the runtime runs
 * makes getContextObject(0) return the kernel context manager immediately.
 *
 * The constructor only needs the ABI shape of the returned sp<ProcessState>:
 * a single pointer with a non-trivial return (sret). The smart pointer is
 * intentionally leaked; the process is short-lived.
 */

struct SpProcessState {
    void *ptr;
    ~SpProcessState() {}
};

extern SpProcessState initWithDriver(const char *) asm(
    "_ZN7android12ProcessState14initWithDriverEPKc");

__attribute__((constructor)) static void silver_force_kernel_binder() {
    initWithDriver("/dev/binder");
}
