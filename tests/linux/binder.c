/* `/dev/binder` bridge probe.
 *
 * 1. opens the device, checks BINDER_VERSION == 8;
 * 2. submits one BC_ENTER_LOOPER through BINDER_WRITE_READ;
 * 3. submits a real BC_TRANSACTION to the context manager (handle 0) asking
 *    `getService("android.echo")` and checks the returned flat handle.
 *
 * The shim keeps the parcel inline after the 64-byte transaction struct, so
 * this probe does not need a second userspace buffer.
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
static void put32(unsigned char *out, unsigned at, unsigned value) {
    out[at] = value;
    out[at + 1] = value >> 8;
    out[at + 2] = value >> 16;
    out[at + 3] = value >> 24;
}
static void put64(unsigned char *out, unsigned at, unsigned long value) {
    for (int i = 0; i < 8; i++) out[at + i] = value >> (i * 8);
}
static unsigned get32(const unsigned char *in, unsigned at) {
    return in[at] | (in[at + 1] << 8) | (in[at + 2] << 16) | (in[at + 3] << 24);
}
static unsigned long get64(const unsigned char *in, unsigned at) {
    unsigned long value = 0;
    for (int i = 7; i >= 0; i--) value = (value << 8) | in[at + i];
    return value;
}

struct write_read {
    unsigned long write_size, write_consumed, write_buffer;
    unsigned long read_size, read_consumed, read_buffer;
};

/* string16: i32 unit count, UTF-16LE units, terminating NUL, pad to 4 bytes. */
static unsigned string16(unsigned char *out, unsigned at, const char *text) {
    unsigned n = 0;
    while (text[n]) n++;
    put32(out, at, n);
    at += 4;
    for (unsigned i = 0; i < n; i++) {
        out[at + i * 2] = text[i];
        out[at + i * 2 + 1] = 0;
    }
    at += n * 2;
    at += 2; /* the NUL code unit */
    while (at & 3) out[at++] = 0;
    return at;
}

static int transact(long fd, unsigned code, const unsigned char *write, unsigned write_len,
                    unsigned char *read, unsigned read_len) {
    struct write_read wr;
    wr.write_size = write_len;
    wr.write_consumed = 0;
    wr.write_buffer = (unsigned long)write;
    wr.read_size = read_len;
    wr.read_consumed = 0;
    wr.read_buffer = (unsigned long)read;
    long r = sys3(29, fd, 0xC0306201, (long)&wr);
    if (r != 0) return -1;
    if (wr.write_consumed != write_len) return -2;
    return (int)wr.read_consumed;
}


/* Top-byte-ignore check: map a page, store a word, then read it back through
 * a tagged pointer. A working TBI makes the top byte irrelevant. */
static void tbi_test(void) {
    long page = sys6(222, 0, 4096, 3, 0x22, -1, 0);
    if (page < 0) {
        put("TBI SKIP\n", 9);
        return;
    }
    volatile unsigned int *plain = (volatile unsigned int *)page;
    *plain = 0x5A5A1234u;
    volatile unsigned int *tagged =
        (volatile unsigned int *)((unsigned long)page | 0x0200000000000000UL);
    if (*tagged == 0x5A5A1234u) {
        put("TBI OK\n", 7);
    } else {
        put("TBI FAIL\n", 9);
    }
}

void _start(void) {
    tbi_test();
    long fd = sys3(56, -100, (long)"/dev/binder", 2);
    num("open binder: ", fd);
    if (fd < 0) { put("BINDER BRIDGE FAIL\n", 20); sys3(93, 1, 0, 0); for (;;) {} }

    int version = 0;
    sys3(29, fd, 0xC0046209, (long)&version);
    num("version: ", version);

    /* 1. one BC_ENTER_LOOPER */
    unsigned char read[512];
    unsigned char write[512];
    put32(write, 0, 0x630c);
    int used = transact(fd, 0, write, 4, read, sizeof(read));
    num("write_read: ", used);

    /* 2. BC_TRANSACTION handle 0, code 1 (getService), inline parcel. */
    unsigned char txn_write[256];
    unsigned char parcel[128];
    unsigned parcel_len = string16(parcel, 0, "android.os.IServiceManager");
    parcel_len = string16(parcel, parcel_len, "android.echo");

    put32(txn_write, 0, 0x40406300); /* BC_TRANSACTION */
    unsigned char *tx = txn_write + 4;
    for (unsigned i = 0; i < 64; i++) tx[i] = 0;
    put64(tx, 0, 0); /* target handle 0 */
    put32(tx, 16, 1); /* GET_SERVICE */
    put32(tx, 20, 0); /* flags */
    put64(tx, 32, parcel_len);
    put64(tx, 40, 0); /* offsets_size */
    put64(tx, 48, (unsigned long)(txn_write + 68)); /* data.buffer */
    for (unsigned i = 0; i < parcel_len; i++) txn_write[68 + i] = parcel[i];

    used = transact(fd, 0, txn_write, 68 + parcel_len, read, sizeof(read));
    num("getService reply: ", used);

    int ok = version == 8 && used >= 72;
    if (ok) {
        unsigned complete = get32(read, 0);
        unsigned reply_cmd = get32(read, 4);
        num("  complete: ", complete);
        num("  reply: ", reply_cmd);
        /* AIDL reply: NO_EXCEPTION status, then flat_binder_object. */
        unsigned long handle = get64(read, 84);
        num("  handle: ", handle);
        ok = complete == 0x7206 && reply_cmd == 0x80407203 && handle == 1;
    }

    /* 3. listServices (AIDL code 6) with the stable interface-token preamble.
     *    The reply carries status=0, count=1 and "android.echo". */
    if (ok) {
        unsigned char lp[192];
        unsigned plen = 0;
        unsigned pre[3] = { 0x80000000u, 0xffffffffu, 0x53595354u };
        for (unsigned i = 0; i < 3; i++) {
            lp[plen + 0] = pre[i] & 0xff;
            lp[plen + 1] = (pre[i] >> 8) & 0xff;
            lp[plen + 2] = (pre[i] >> 16) & 0xff;
            lp[plen + 3] = (pre[i] >> 24) & 0xff;
            plen += 4;
        }
        plen = string16(lp, plen, "android.os.IServiceManager");
        put32(lp, plen, 0); /* dumpPriority */
        plen += 4;

        unsigned char lw[320];
        put32(lw, 0, 0x40406300);
        unsigned char *lt = lw + 4;
        for (unsigned i = 0; i < 64; i++) lt[i] = 0;
        put64(lt, 0, 0);
        put32(lt, 16, 6); /* LIST_SERVICES */
        put32(lt, 20, 0x10);
        put64(lt, 32, plen);
        put64(lt, 48, (unsigned long)(lw + 68));
        for (unsigned i = 0; i < plen; i++) lw[68 + i] = lp[i];
        used = transact(fd, 0, lw, 68 + plen, read, sizeof(read));
        num("list reply: ", used);
        if (used >= 72) {
            unsigned status = get32(read, 72);
            unsigned count = get32(read, 76);
            num("  status: ", status);
            num("  count: ", count);
            ok = status == 0 && count == 1;
        } else {
            ok = 0;
        }
    }

    /* 4. addService with a local node, then getService returns a handle. */
    unsigned long node_handle = 0;
    if (ok) {
        unsigned char np[192];
        unsigned nlen = string16(np, 0, "android.os.IServiceManager");
        nlen = string16(np, nlen, "silver.node");
        put32(np, nlen, 0x73622a85u); nlen += 4; /* BINDER_TYPE_BINDER */
        put32(np, nlen, 0); nlen += 4;           /* flags */
        put64(np, nlen, 0x12345678UL); nlen += 8;/* binder pointer */
        put64(np, nlen, 0); nlen += 8;           /* cookie */
        put32(np, nlen, 0); nlen += 4;           /* allowIsolated */
        put32(np, nlen, 0); nlen += 4;           /* dumpPriority */

        unsigned char aw[320];
        put32(aw, 0, 0x40406300);
        unsigned char *at = aw + 4;
        for (unsigned i = 0; i < 64; i++) at[i] = 0;
        put64(at, 0, 0);
        put32(at, 16, 5); /* ADD_SERVICE */
        put64(at, 32, nlen);
        put64(at, 48, (unsigned long)(aw + 68));
        for (unsigned i = 0; i < nlen; i++) aw[68 + i] = np[i];
        used = transact(fd, 0, aw, 68 + nlen, read, sizeof(read));
        num("addService reply: ", used);
        ok = used >= 72 && get32(read, 72) == 0;

        unsigned char gp[128];
        unsigned glen = string16(gp, 0, "android.os.IServiceManager");
        glen = string16(gp, glen, "silver.node");
        unsigned char gw[256];
        put32(gw, 0, 0x40406300);
        unsigned char *gt = gw + 4;
        for (unsigned i = 0; i < 64; i++) gt[i] = 0;
        put64(gt, 0, 0);
        put32(gt, 16, 1); /* GET_SERVICE */
        put64(gt, 32, glen);
        put64(gt, 48, (unsigned long)(gw + 68));
        for (unsigned i = 0; i < glen; i++) gw[68 + i] = gp[i];
        used = transact(fd, 0, gw, 68 + glen, read, sizeof(read));
        num("node getService reply: ", used);
        node_handle = get64(read, 84);
        num("  node handle: ", node_handle);
        ok = ok && used >= 72 && get32(read, 72) == 0
             && get32(read, 76) == 0x73682a85u && node_handle >= 0x40000000UL;
    }

    /* 5. sync transaction to the node, then reply routing. */
    if (ok) {
        unsigned char sw[256];
        put32(sw, 0, 0x40406300);
        unsigned char *st = sw + 4;
        for (unsigned i = 0; i < 64; i++) st[i] = 0;
        put64(st, 0, node_handle);
        put32(st, 16, 42);
        put32(st, 20, 0);
        put64(st, 32, 4);
        put64(st, 48, (unsigned long)(sw + 68));
        put32(sw, 68, 0xdeadbeef);
        unsigned char dummy[4];
        used = transact(fd, 0, sw, 72, read, sizeof(read));
        num("node txn complete: ", used);
        ok = used >= 4 && get32(read, 0) == 0x7206;

        used = transact(fd, 0, dummy, 0, read, sizeof(read));
        num("owner BR_TRANSACTION: ", used);
        ok = ok && used >= 68 && get32(read, 0) == 0x80407202
             && get64(read, 12) == 0x12345678UL && get32(read, 20) == 42
             && get32(read, 72) == 0xdeadbeef;

        unsigned char rw[256];
        put32(rw, 0, 0x40406301); /* BC_REPLY */
        unsigned char *rt = rw + 4;
        for (unsigned i = 0; i < 64; i++) rt[i] = 0;
        put64(rt, 0, 0);
        put32(rt, 16, 42);
        put64(rt, 32, 4);
        put64(rt, 48, (unsigned long)(rw + 68));
        put32(rw, 68, 0xcafef00d);
        used = transact(fd, 0, rw, 72, read, sizeof(read));
        num("reply ack: ", used);

        used = transact(fd, 0, dummy, 0, read, sizeof(read));
        num("client BR_REPLY: ", used);
        ok = ok && used >= 68 && get32(read, 0) == 0x80407203
             && get32(read, 72) == 0xcafef00d;
    }

    if (ok) { put("BINDER BRIDGE PASS\n", 20); sys3(93, 0, 0, 0); }
    else { put("BINDER BRIDGE FAIL\n", 20); sys3(93, 1, 0, 0); }
    for (;;) {}
}
