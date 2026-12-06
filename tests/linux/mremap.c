/* mremap(2) proof: grow with MREMAP_MAYMOVE, shrink in place, grow back in
 * place, and move with MREMAP_FIXED. Data must survive every step.
 *
 *   linuxrun /sfs/linux-mremap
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

static void fail(const char *text, long length) {
    put(text, length);
    sys6(93, 1, 0, 0, 0, 0, 0);
}

static unsigned char *map(unsigned long length) {
    long value = sys6(222, 0, (long)length, 3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (value < 0 && value > -4096) {
        fail("mremap: mmap failed\n", 20);
    }
    return (unsigned char *)value;
}

static void paint(unsigned char *base, unsigned long length, unsigned seed) {
    for (unsigned long i = 0; i < length; i++) {
        base[i] = (unsigned char)(seed + i * 7);
    }
}

static int check(unsigned char *base, unsigned long length, unsigned seed) {
    for (unsigned long i = 0; i < length; i++) {
        if (base[i] != (unsigned char)(seed + i * 7)) {
            return 0;
        }
    }
    return 1;
}

void _start(void) {
    const unsigned long PAGE = 4096;
    unsigned char *first = map(2 * PAGE);
    paint(first, 2 * PAGE, 11);

    long grown = sys6(216, (long)first, 2 * PAGE, 8 * PAGE, 1 /* MAYMOVE */, 0, 0);
    if (grown < 0 && grown > -4096) {
        fail("mremap: grow failed\n", 20);
    }
    unsigned char *wide = (unsigned char *)grown;
    if (!check(wide, 2 * PAGE, 11)) {
        fail("mremap: grow lost data\n", 23);
    }
    paint(wide + 7 * PAGE, PAGE, 91);

    long shrunk = sys6(216, (long)wide, 8 * PAGE, PAGE, 0, 0, 0);
    if (shrunk != grown) {
        fail("mremap: shrink moved\n", 21);
    }
    if (!check(wide, PAGE, 11)) {
        fail("mremap: shrink lost data\n", 25);
    }

    long regrown = sys6(216, shrunk, PAGE, 2 * PAGE, 0, 0, 0);
    if (regrown != shrunk) {
        fail("mremap: in-place grow failed\n", 29);
    }
    if (!check(wide, PAGE, 11)) {
        fail("mremap: regrow lost data\n", 24);
    }
    paint(wide + PAGE, PAGE, 37);

    const unsigned long target = 0x48000000;
    long moved = sys6(216, regrown, 2 * PAGE, 4 * PAGE, 3 /* MAYMOVE|FIXED */, target, 0);
    if (moved != (long)target) {
        fail("mremap: fixed move failed\n", 26);
    }
    unsigned char *final = (unsigned char *)moved;
    if (!check(final, PAGE, 11) || !check(final + PAGE, PAGE, 37)) {
        fail("mremap: move lost data\n", 23);
    }
    if (sys6(215, moved, 4 * PAGE, 0, 0, 0, 0) != 0) {
        fail("mremap: munmap failed\n", 22);
    }

    put("mremap ok\n", 10);
    sys6(93, 0, 0, 0, 0, 0, 0);
    for (;;) {
    }
}
