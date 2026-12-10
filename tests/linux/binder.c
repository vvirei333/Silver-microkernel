/* `/dev/binder` transport probe.
 *
 * Freestanding Linux-ABI test: opens the binder device, asks for the protocol
 * version, sets the thread limit and submits one `BC_ENTER_LOOPER` through
 * `BINDER_WRITE_READ`. It prints the values a real libbinder would check.
 *
 * Expected on the skeleton:
 *   open binder: 3
 *   version: 8
 *   set_max_threads: 0
 *   write_read: 0 consumed=4 read=0
 */
static long sys6(long n, long a, long b, long c, long d, long e, long f) {
    register long x8 __asm__("x8") = n;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    register long x3 __asm__("x3") = d;
    register long x4 __asm__("x4") = e;
    register long x5 __asm__("x5") = f;
    __asm__ volatile("svc #0" : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}
static long sys3(long n, long a, long b, long c) { return sys6(n, a, b, c, 0, 0, 0); }

static void put(const char *s, unsigned n) { sys3(64, 1, (long)s, n); }
static void num(const char *label, long v) {
    char d[24];
    int c = 0;
    unsigned long u = v < 0 ? (unsigned long)-v : (unsigned long)v;
    do { d[c++] = '0' + u % 10; u /= 10; } while (u);
    unsigned ll = 0;
    while (label[ll]) ll++;
    put(label, ll);
    char o[24];
    int i = 0;
    if (v < 0) o[i++] = '-';
    while (c) o[i++] = d[--c];
    o[i++] = '\n';
    put(o, i);
}

struct write_read {
    unsigned long write_size;
    unsigned long write_consumed;
    unsigned long write_buffer;
    unsigned long read_size;
    unsigned long read_consumed;
    unsigned long read_buffer;
};

void _start(void) {
    /* open("/dev/binder", O_RDWR) */
    long fd = sys3(56, -100, (long)"/dev/binder", 2);
    num("open binder: ", fd);
    if (fd < 0) {
        put("BINDER PROBE FAIL\n", 18);
        sys3(93, 1, 0, 0);
        for (;;) {}
    }

    /* BINDER_VERSION = _IOWR('b', 9, int) */
    int version = 0;
    long r = sys3(29, fd, 0xC0046209, (long)&version);
    num("version: ", version);

    /* BINDER_SET_MAX_THREADS = _IOW('b', 5, int) */
    int max_threads = 0;
    r = sys3(29, fd, 0x40046205, (long)&max_threads);
    num("set_max_threads: ", r);

    /* BINDER_WRITE_READ with one BC_ENTER_LOOPER (0x630c). */
    unsigned int command = 0x630c;
    char read_buffer[64];
    struct write_read wr;
    wr.write_size = 4;
    wr.write_consumed = 0;
    wr.write_buffer = (unsigned long)&command;
    wr.read_size = sizeof(read_buffer);
    wr.read_consumed = 0;
    wr.read_buffer = (unsigned long)read_buffer;
    r = sys3(29, fd, 0xC0306201, (long)&wr);
    num("write_read: ", r);
    num("  consumed: ", (long)wr.write_consumed);
    num("  read: ", (long)wr.read_consumed);

    int ok = version == 8 && r == 0 && wr.write_consumed == 4 && wr.read_consumed == 0;
    if (ok) {
        put("BINDER PROBE PASS\n", 18);
        sys3(93, 0, 0, 0);
    } else {
        put("BINDER PROBE FAIL\n", 18);
        sys3(93, 1, 0, 0);
    }
    for (;;) {}
}
