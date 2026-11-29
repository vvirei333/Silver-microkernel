/* Ordinary-file ftruncate: growth zero-fill, shrink, and regrow.
 *
 *   linuxrun /sfs/linux-ftruncate
 *
 * Expected: "ftruncate ok" and exit 0.
 *
 * Runs the same checks on RamFs (/tmp) and SFS (/sfs). Shrinking must free
 * the tail, and a later grow must expose zeros rather than stale bytes.
 */
static long sys6(long n, long a, long b, long c, long d, long e, long f) {
    register long x8 __asm__("x8") = n;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    register long x3 __asm__("x3") = d;
    register long x4 __asm__("x4") = e;
    register long x5 __asm__("x5") = f;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}
static long sys4(long n, long a, long b, long c, long d) {
    return sys6(n, a, b, c, d, 0, 0);
}
static long sys3(long n, long a, long b, long c) {
    return sys6(n, a, b, c, 0, 0, 0);
}
static long sys2(long n, long a, long b) { return sys6(n, a, b, 0, 0, 0, 0); }
static long sys1(long n, long a);
static int fail(const char *message, long length) {
    sys3(64, 1, (long)message, length);
    sys3(93, 1, 0, 0);
    return 1;
}
static int run(const char *path, const char *name) {
    const long AT_FDCWD = -100;
    const long SEEK_END = 2;
    const long PAGE = 4096;
    const long BIG = 5 * PAGE + 7;
    unsigned char buf[16];
    long fd = sys4(56, AT_FDCWD, (long)path,
                   0x242 /* O_RDWR|O_CREAT|O_TRUNC */, 0600);
    if (fd < 0) {
        (void)name;
        fail("ftruncate open failed\n", 23);
        return 1;
    }
    if (sys3(64, fd, (long)"ABCD", 4) != 4) {
        fail("ftruncate write failed\n", 22);
    }
    if (sys2(46, fd, 8) != 0) {
        fail("ftruncate grow failed\n", 21);
    }
    if (sys3(62, fd, 0, SEEK_END) != 8) {
        fail("ftruncate grow size\n", 19);
    }
    if (sys4(67, fd, (long)buf, 8, 0) != 8 || buf[0] != 'A' || buf[1] != 'B'
        || buf[2] != 'C' || buf[3] != 'D' || buf[4] != 0 || buf[5] != 0
        || buf[6] != 0 || buf[7] != 0) {
        fail("ftruncate grow zeros\n", 21);
    }
    if (sys2(46, fd, 2) != 0 || sys3(62, fd, 0, SEEK_END) != 2) {
        fail("ftruncate shrink failed\n", 23);
    }
    if (sys4(67, fd, (long)buf, 4, 0) != 2 || buf[0] != 'A' || buf[1] != 'B') {
        fail("ftruncate shrink data\n", 21);
    }
    /* A write past EOF must zero the gap instead of exposing old bytes. */
    if (sys4(68, fd, (long)"Q", 1, 5) != 1 || sys3(62, fd, 0, SEEK_END) != 6) {
        fail("ftruncate gap write failed\n", 26);
    }
    if (sys4(67, fd, (long)buf, 6, 0) != 6 || buf[0] != 'A' || buf[1] != 'B'
        || buf[2] != 0 || buf[3] != 0 || buf[4] != 0 || buf[5] != 'Q') {
        fail("ftruncate gap not zero\n", 24);
    }
    if (sys2(46, fd, 2) != 0 || sys2(46, fd, 6) != 0) {
        fail("ftruncate regrow failed\n", 23);
    }
    if (sys4(67, fd, (long)buf, 6, 0) != 6 || buf[0] != 'A' || buf[1] != 'B'
        || buf[2] != 0 || buf[3] != 0 || buf[4] != 0 || buf[5] != 0) {
        fail("ftruncate regrow zeros\n", 23);
    }
    if (sys2(46, fd, BIG) != 0 || sys3(62, fd, 0, SEEK_END) != BIG) {
        fail("ftruncate big grow failed\n", 25);
    }
    if (sys4(68, fd, (long)"Z", 1, BIG - 1) != 1) {
        fail("ftruncate big write failed\n", 26);
    }
    if (sys2(46, fd, 2 * PAGE) != 0) {
        fail("ftruncate big shrink failed\n", 27);
    }
    if (sys2(46, fd, BIG) != 0) {
        fail("ftruncate big regrow failed\n", 27);
    }
    if (sys4(67, fd, (long)buf, 1, BIG - 1) != 1 || buf[0] != 0) {
        fail("ftruncate freed tail stale\n", 27);
    }
    if (sys2(46, fd, 0) != 0 || sys3(62, fd, 0, SEEK_END) != 0) {
        fail("ftruncate zero failed\n", 22);
    }
    sys1(57, fd);
    sys3(35, AT_FDCWD, (long)path, 0);
    return 0;
}
static long sys1(long n, long a) { return sys6(n, a, 0, 0, 0, 0, 0); }
void _start(void) {
    if (run("/tmp/ftruncate.dat", "ftruncate tmp open\n")) {
        return;
    }
    sys3(34, -100, (long)"/sfs/tmp", 0777); /* SFS-backed scratch dir */
    if (run("/sfs/tmp/ftruncate.dat", "ftruncate sfs open\n")) {
        return;
    }
    sys3(64, 1, (long)"ftruncate ok\n", 13);
    sys1(93, 0);
    for (;;) {
    }
}