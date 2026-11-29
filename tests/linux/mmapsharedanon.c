/* MAP_SHARED|MAP_ANONYMOUS memory and its lifetime across fork.
 *
 *   linuxrun /sfs/linux-mmapsharedanon
 *
 * Expected: "mmap shared anon ok" and exit 0.
 *
 * The two pages live in one VmObject. A child writes one page, exits and
 * the parent must see the store; mprotect may add write because this is not
 * a read-only file mapping.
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
static long sys1(long n, long a) { return sys6(n, a, 0, 0, 0, 0, 0); }
static int fail(const char *message, long length) {
    sys3(64, 1, (long)message, length);
    sys3(93, 1, 0, 0);
    return 1;
}
void _start(void) {
    const long PROT_READ = 1;
    const long PROT_WRITE = 2;
    const long MAP_SHARED = 0x01;
    const long MAP_ANONYMOUS = 0x20;
    const long PAGE = 4096;
    const long SIZE = 3 * PAGE;
    const long MS_SYNC = 4;
    unsigned char *map;

    map = (unsigned char *)sys6(222, 0, SIZE, PROT_READ | PROT_WRITE,
                                MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if ((long)map < 0) {
        fail("shared anon mmap failed\n", 25);
    }
    if (map[0] != 0 || map[PAGE] != 0 || map[2 * PAGE] != 0) {
        fail("shared anon not zeroed\n", 24);
    }
    map[0] = 'A';
    map[PAGE] = 'B';
    if (sys3(227, (long)map, SIZE, MS_SYNC) != 0) {
        fail("shared anon msync failed\n", 26);
    }

    long pid = sys6(220, 17, 0, 0, 0, 0, 0);
    if (pid == 0) {
        if (map[0] != 'A' || map[PAGE] != 'B' || map[2 * PAGE] != 0) {
            fail("child lost shared anon\n", 23);
        }
        map[0] = 'C';
        map[2 * PAGE] = 'Z';
        sys1(93, 0);
        for (;;) {
        }
    }
    if (pid < 0) {
        fail("shared anon fork failed\n", 25);
    }
    long status = 0;
    if (sys4(260, pid, (long)&status, 0, 0) != pid || status != 0) {
        fail("shared anon child exit\n", 23);
    }
    if (map[0] != 'C' || map[PAGE] != 'B' || map[2 * PAGE] != 'Z') {
        fail("shared anon child invisible\n", 27);
    }

    /* Re-granting write must leave the shared PTE read-only, so the store
      still records dirt and maps the same object page writable. */
    if (sys3(226, (long)map, PAGE, PROT_READ) != 0 ||
        sys3(226, (long)map, PAGE, PROT_READ | PROT_WRITE) != 0) {
        fail("shared anon mprotect failed\n", 27);
    }
    map[0] = 'D';
    if (map[0] != 'D') {
        fail("shared anon mprotect store\n", 27);
    }

    /* A read-only anon shared mapping can gain write: there is no file mode
      to check. */
    unsigned char *ro = (unsigned char *)sys6(222, 0, PAGE, PROT_READ,
                                              MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if ((long)ro < 0) {
        fail("shared anon ro mmap failed\n", 28);
    }
    if (sys3(226, (long)ro, PAGE, PROT_READ | PROT_WRITE) != 0) {
        fail("shared anon ro mprotect failed\n", 30);
    }
    ro[0] = 'E';
    if (ro[0] != 'E') {
        fail("shared anon ro store failed\n", 29);
    }
    sys2(215, (long)ro, PAGE);

    /* MAP_FIXED_NOREPLACE must not replace the live region. */
    long repl = sys6(222, (long)map, PAGE, PROT_READ,
                    0x02 | MAP_ANONYMOUS | 0x100000, -1, 0);
    if (repl != -17 || map[0] != 'D') {
        fail("fixed-noreplace wrong\n", 23);
    }

    sys2(215, (long)map, SIZE);
    sys3(64, 1, (long)"mmap shared anon ok\n", 20);
    sys3(93, 0, 0, 0);
    for (;;) {
    }
}
