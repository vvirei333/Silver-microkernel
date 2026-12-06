/* Lazy anonymous COW: a page the parent faulted lives in the shared object,
 * so the child's first write finds an existing read-only PTE. The fault path
 * must repoint that descriptor instead of failing "slot already mapped".
 *
 *   linuxrun /sfs/linux-lazycow
 *
 * Expected: "lazy cow ok" and exit 0.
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

static void put(const char *text, long length) {
    sys6(64, 1, (long)text, length, 0, 0, 0);
}

static void die(const char *text, long length) {
    put(text, length);
    sys6(93, 1, 0, 0, 0, 0, 0);
}

static void wait_child(long pid, int *status) {
    sys6(260, pid, (long)status, 0, 0, 0, 0);
}

void _start(void) {
    const unsigned long page = 4096;
    long map = sys6(222, 0, 2 * page, 3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (map < 0 && map > -4096) {
        die("lazycow: mmap failed\n", 21);
    }
    volatile unsigned char *base = (volatile unsigned char *)map;
    /* Fault page 0 in the parent: it becomes an object page, mapped RO when
     * the child inherits the address space. Page 1 stays untouched. */
    base[0] = 0x11;
    base[page] = 0x22;

    long child = sys6(220 /* clone */, 17 /* SIGCHLD */, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (base[0] != 0x11 || base[page] != 0x22) {
            die("lazycow: child lost data\n", 23);
        }
        /* Both stores hit a read-only COW descriptor. */
        base[0] = 0x33;
        base[page] = 0x44;
        if (base[0] != 0x33 || base[page] != 0x44) {
            die("lazycow: child write failed\n", 25);
        }
        sys6(93, 0, 0, 0, 0, 0, 0);
        for (;;) {
        }
    }
    if (child < 0) {
        die("lazycow: clone failed\n", 21);
    }
    int status = 0;
    wait_child(child, &status);
    if ((status & 0x7f) != 0 || ((status >> 8) & 0xff) != 0) {
        die("lazycow: child status bad\n", 24);
    }
    if (base[0] != 0x11 || base[page] != 0x22) {
        die("lazycow: parent page changed\n", 26);
    }
    put("lazy cow ok\n", 12);
    sys6(93, 0, 0, 0, 0, 0, 0);
    for (;;) {
    }
}
