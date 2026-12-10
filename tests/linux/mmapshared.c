/* Writable MAP_SHARED SFS mapping and msync write-back.
 *
 *   linuxrun /sfs/linux-mmapshared
 *
 * Expected: "mmap shared ok" and exit 0.
 *
 * A three-page /tmp file is mapped MAP_SHARED|PROT_WRITE. Stores update the
 * cached object page, msync writes dirty pages to SFS while keeping the dirty
 * bit sticky for stores through an already-writable PTE, and munmap flushes
 * the rest. A normal pwrite must update the same cached pages in place so it
 * is visible through the live mapping and a later write-back cannot restore
 * the old bytes. Reopening the file must see every store.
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
static unsigned char initial[3 * 4096];
void _start(void) {
    const long AT_FDCWD = -100;
    const long PROT_READ = 1;
    const long PROT_WRITE = 2;
    const long MAP_SHARED = 0x01;
    const long PAGE = 4096;
    const long SIZE = 3 * PAGE;
    const long MS_SYNC = 4;
    unsigned char probe[8];
    unsigned char *map;
    long fd;

    for (long i = 0; i < SIZE; i++) {
        initial[i] = (unsigned char)(i / PAGE);
    }
    fd = sys4(56, AT_FDCWD, (long)"/tmp/mmapshared.dat",
              0x242 /* O_RDWR|O_CREAT|O_TRUNC */, 0600);
    if (fd < 0) {
        fail("shared open failed\n", 19);
    }
    if (sys4(68, fd, (long)initial, SIZE, 0) != SIZE) {
        fail("shared seed failed\n", 19);
    }
    map = (unsigned char *)sys6(222, 0, SIZE,
                                PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if ((long)map < 0) {
        fail("shared mmap failed\n", 20);
    }
    if (map[0] != 0 || map[PAGE] != 1 || map[2 * PAGE] != 2) {
        fail("shared content wrong\n", 22);
    }

    /* A shared cache is updated even when no page is dirty yet. */
    if (sys4(68, fd, (long)"C", 1, 0) != 1 || map[0] != 'C') {
        fail("pwrite clean shared invisible\n", 30);
    }

    /* One dirty page keeps the object alive for a pwrite to another, clean
      cached page; the write must be visible through the live mapping. */
    map[2 * PAGE + 3] = 'D';
    if (sys4(68, fd, (long)"P", 1, 0) != 1 || map[0] != 'P') {
        fail("pwrite mixed page invisible\n", 28);
    }

    map[0] = 'X';
    map[PAGE + 5] = 'Y';
    if (sys3(227, (long)map, 2 * PAGE, MS_SYNC) != 0) {
        fail("first msync failed\n", 19);
    }
    if (sys4(67, fd, (long)probe, 1, 0) != 1 || probe[0] != 'X') {
        fail("msync page0 wrong\n", 18);
    }
    if (sys4(67, fd, (long)probe, 1, PAGE + 5) != 1 || probe[0] != 'Y') {
        fail("msync page1 wrong\n", 18);
    }
    if (sys4(67, fd, (long)probe, 1, 2 * PAGE) != 1 || probe[0] != 2) {
        fail("msync flushed too much\n", 24);
    }

    /* An ordinary pwrite must update the live cached page, otherwise the
      next mapping write-back would put the old byte back. */
    if (sys4(68, fd, (long)"W", 1, 0) != 1) {
        fail("pwrite shared failed\n", 23);
    }
    if (map[0] != 'W') {
        fail("pwrite shared invisible\n", 25);
    }
    if (sys4(67, fd, (long)probe, 1, 0) != 1 || probe[0] != 'W') {
        fail("pwrite backend wrong\n", 22);
    }

    /* A store through the still-writable PTE after msync must be covered by
      the next write-back. */
    map[0] = 'x';
    map[2 * PAGE + 7] = 'Z';
    if (sys3(227, (long)map, SIZE, MS_SYNC) != 0) {
        fail("second msync failed\n", 20);
    }
    if (sys4(67, fd, (long)probe, 1, 0) != 1 || probe[0] != 'x') {
        fail("second msync page0 wrong\n", 25);
    }
    if (sys4(67, fd, (long)probe, 1, 2 * PAGE + 7) != 1 || probe[0] != 'Z') {
        fail("second msync page2 wrong\n", 25);
    }
    if (sys4(67, fd, (long)probe, 1, 2 * PAGE + 3) != 1 || probe[0] != 'D') {
        fail("mixed page write lost\n", 22);
    }

    /* No msync this time: munmap itself must write the last store back. */
    map[2 * PAGE + 8] = 'M';
    if (sys2(215, (long)map, SIZE) != 0) {
        fail("shared munmap failed\n", 22);
    }
    if (sys4(67, fd, (long)probe, 1, 2 * PAGE + 8) != 1 || probe[0] != 'M') {
        fail("munmap flush wrong\n", 18);
    }

    /* A shared mapping of an O_RDONLY file must not gain write through
      mprotect; the same file mapped O_RDWR may stay writable. */
    long rofd = sys4(56, AT_FDCWD, (long)"/tmp/mmapshared.dat", 0, 0);
    if (rofd < 0) {
        fail("read-only reopen failed\n", 23);
    }
    map = (unsigned char *)sys6(222, 0, PAGE, PROT_READ, MAP_SHARED, rofd, 0);
    if ((long)map < 0) {
        fail("read-only shared mmap failed\n", 27);
    }
    if (sys3(226, (long)map, PAGE, PROT_READ | PROT_WRITE) >= 0) {
        fail("read-only shared gained write\n", 28);
    }
    sys2(215, (long)map, PAGE);
    sys1(57, rofd);

    map = (unsigned char *)sys6(222, 0, SIZE, PROT_READ, MAP_SHARED, fd, 0);
    if ((long)map < 0 || map[0] != 'x' || map[2 * PAGE + 7] != 'Z' ||
        map[2 * PAGE + 8] != 'M') {
        fail("shared remap wrong\n", 20);
    }
    sys2(215, (long)map, SIZE);
    sys1(57, fd);
    sys3(35, AT_FDCWD, (long)"/tmp/mmapshared.dat", 0);

    /* A child exiting while the mapping is live must flush its dirty pages
      during teardown, and the parent must see the shared object pages. */
    fd = sys4(56, AT_FDCWD, (long)"/tmp/mmapsharedfork.dat", 0x242, 0600);
    if (fd < 0) {
        fail("fork file open failed\n", 21);
    }
    if (sys4(68, fd, (long)initial, 2 * PAGE, 0) != 2 * PAGE) {
        fail("fork file seed failed\n", 22);
    }
    map = (unsigned char *)sys6(222, 0, 2 * PAGE,
                                PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if ((long)map < 0) {
        fail("fork shared mmap failed\n", 24);
    }
    long pid = sys6(220, 17, 0, 0, 0, 0, 0);
    if (pid == 0) {
        map[0] = 'C';
        map[PAGE] = 'D';
        sys1(93, 0);
        for (;;) {
        }
    }
    if (pid < 0) {
        fail("fork failed\n", 11);
    }
    long status = 0;
    if (sys4(260, pid, (long)&status, 0, 0) != pid || status != 0) {
        fail("child did not exit cleanly\n", 25);
    }
    if (map[0] != 'C' || map[PAGE] != 'D') {
        fail("child shared writes invisible\n", 27);
    }
    if (sys4(67, fd, (long)probe, 1, 0) != 1 || probe[0] != 'C') {
        fail("child exit flush page0 wrong\n", 27);
    }
    if (sys4(67, fd, (long)probe, 1, PAGE) != 1 || probe[0] != 'D') {
        fail("child exit flush page1 wrong\n", 27);
    }
    sys2(215, (long)map, 2 * PAGE);
    sys1(57, fd);
    sys3(35, AT_FDCWD, (long)"/tmp/mmapsharedfork.dat", 0);

    /* A long dirty run must be written back in batches, not one block
      request per page; check the first and last bytes of each end. */
    const long BATCH_PAGES = 40;
    const long BATCH_SIZE = BATCH_PAGES * PAGE;
    fd = sys4(56, AT_FDCWD, (long)"/tmp/mmapsharedbatch.dat", 0x242, 0600);
    if (fd < 0 || sys4(68, fd, (long)"x", 1, BATCH_SIZE - 1) != 1) {
        fail("batch file create failed\n", 25);
    }
    map = (unsigned char *)sys6(222, 0, BATCH_SIZE,
                                PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if ((long)map < 0) {
        fail("batch mmap failed\n", 20);
    }
    for (long i = 0; i < BATCH_PAGES; i++) {
        map[i * PAGE] = (unsigned char)('a' + i % 26);
        map[i * PAGE + 1] = (unsigned char)i;
    }
    if (sys3(227, (long)map, BATCH_SIZE, MS_SYNC) != 0) {
        fail("batch msync failed\n", 21);
    }
    for (long i = 0; i < BATCH_PAGES; i += 13) {
        if (sys4(67, fd, (long)probe, 1, i * PAGE) != 1 ||
            probe[0] != (unsigned char)('a' + i % 26)) {
            fail("batch first byte wrong\n", 25);
        }
        if (sys4(67, fd, (long)probe, 1, i * PAGE + 1) != 1 ||
            probe[0] != (unsigned char)i) {
            fail("batch second byte wrong\n", 26);
        }
    }
    sys2(215, (long)map, BATCH_SIZE);
    sys1(57, fd);
    sys3(35, AT_FDCWD, (long)"/tmp/mmapsharedbatch.dat", 0);

    sys3(64, 1, (long)"mmap shared ok\n", 15);
    sys3(93, 0, 0, 0);
    for (;;) {
    }
}