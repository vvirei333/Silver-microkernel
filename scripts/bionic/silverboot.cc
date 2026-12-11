/*
 * Force libbinder onto the kernel binder transport and install a kernel-backed
 * default service manager.
 *
 * This GSI's libbinder defaults ProcessState to the Android 16 RPC
 * servicemanager at /dev/socket/rpc_servicemanager. There is no init and no
 * RPC servicemanager in the bring-up image. Initialise ProcessState with
 * /dev/binder, fetch the handle-0 context object, wrap it in the AIDL
 * service-manager proxy and install that as the C++ default manager. Then
 * `defaultServiceManager()` never builds (and caches) an empty backend.
 *
 * The constructor only needs the ABI shape of `sp<T>`: one pointer with a
 * non-trivial return (sret). Smart pointers are intentionally leaked; the
 * process is short-lived.
 */

struct Sp {
    void *ptr;
    Sp() : ptr(nullptr) {}
    Sp(const Sp &) = default;
    Sp &operator=(const Sp &) = default;
    ~Sp() {}
};

extern Sp processInitWithDriver(const char *) asm(
    "_ZN7android12ProcessState14initWithDriverEPKc");
// Non-static member: the hidden `this` is x0, the explicit argument x1 and
// the returned sp uses the sret pointer in x8.
extern Sp getContextObject(void *, const Sp &) asm(
    "_ZN7android12ProcessState16getContextObjectERKNS_2spINS_7IBinderEEE");
extern Sp aidlAsInterface(const Sp &) asm(
    "_ZN7android2os15IServiceManager11asInterfaceERKNS_2spINS_7IBinderEEE");
extern Sp cppShimFromAidl(const Sp &) asm(
    "_ZN7android51getServiceManagerShimFromAidlServiceManagerForTestsERKNS_2spINS_2os15IServiceManagerEEE");
extern void setDefaultServiceManager(const Sp &) asm(
    "_ZN7android24setDefaultServiceManagerERKNS_2spINS_15IServiceManagerEEE");

extern "C" char *__progname;
extern "C" int strncmp(const char *, const char *, unsigned long);

__attribute__((constructor)) static void silver_force_kernel_binder() {
    // The real servicemanager is itself the context manager: it must call
    // ProcessState::initWithDriver and set its call restriction before any
    // threadpool exists. This preload exists for *clients* of the EL0 broker;
    // initialising ProcessState here would violate that ordering.
    if (__progname && strncmp(__progname, "servicemanager", 14) == 0) {
        return;
    }
    Sp ps = processInitWithDriver("/dev/binder");
    (void)ps;

    Sp empty;
    Sp ctx = getContextObject(ps.ptr, empty);
    if (ctx.ptr == nullptr) {
        return;
    }
    Sp aidl = aidlAsInterface(ctx);
    if (aidl.ptr == nullptr) {
        return;
    }
    Sp shim = cppShimFromAidl(aidl);
    if (shim.ptr == nullptr) {
        return;
    }
    setDefaultServiceManager(shim);
}
