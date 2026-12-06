/* glibc ICU file-mapping probe, mirroring flutter/fml/icu_util.cc:
 *   open(path, O_RDONLY) -> fstat(size) -> mmap(size, PROT_READ, MAP_PRIVATE)
 * and validate the ICU DataHeader the same way udata_checkCommonData does.
 *
 *   linuxrun /sfs/test-icu
 *
 * This exists because the raw-syscall icuprobe maps and reads the same file
 * successfully while the Flutter engine's FileMapping path reports an
 * invalid ICU context. Running through glibc isolates the ABI difference.
 */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static const char PATH[] = "/usr/lib/denial/flutter/data/icudtl.dat";

static int probe(const char *where) {
    int fd = open(PATH, O_RDONLY);
    if (fd < 0) {
        printf("%s: open failed\n", where);
        return 1;
    }
    struct stat st;
    if (fstat(fd, &st) != 0) {
        printf("%s: fstat failed\n", where);
        close(fd);
        return 1;
    }
    printf("%s: fd=%d size=%llu\n", where, fd, (unsigned long long)st.st_size);
    if (st.st_size == 0) {
        close(fd);
        return 1;
    }
    unsigned char *p = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED) {
        printf("%s: mmap failed\n", where);
        close(fd);
        return 1;
    }
    printf("%s: map=%p head=", where, (void *)p);
    for (int i = 0; i < 24; i++) {
        printf("%02x", p[i]);
    }
    printf("\n");
    uint16_t header_size = (uint16_t)(p[0] | (p[1] << 8));
    int magic_ok = p[2] == 0xda && p[3] == 0x27;
    int cmnd_ok = p[12] == 0x43 && p[13] == 0x6d && p[14] == 0x6e && p[15] == 0x44
                  && p[16] == 1;
    unsigned long sum = 0;
    for (size_t i = 0; i < (size_t)st.st_size; i += 4096) {
        sum += p[i];
    }
    printf("%s: header_size=%u magic=%d cmnd=%d is_big_endian=%u charset=%u sum=%lx\n",
           where, header_size, magic_ok, cmnd_ok, p[8], p[9], sum);
    munmap(p, (size_t)st.st_size);
    close(fd);
    return (magic_ok && cmnd_ok) ? 0 : 1;
}

/* The engine maps icudtl.dat at a high first-fit address in its already
 * crowded space. Force the same VA so a page-table bug above the identity
 * map cannot hide behind a fresh-process low mapping. */
static int probe_fixed(unsigned long fixed) {
    int fd = open(PATH, O_RDONLY);
    if (fd < 0) {
        printf("fixed: open failed\n");
        return 1;
    }
    struct stat st;
    if (fstat(fd, &st) != 0) {
        printf("fixed: fstat failed\n");
        close(fd);
        return 1;
    }
    void *want = (void *)fixed;
    unsigned char *p = mmap(want, (size_t)st.st_size, PROT_READ,
                            MAP_PRIVATE | MAP_FIXED, fd, 0);
    if (p == MAP_FAILED) {
        printf("fixed: mmap at %p failed\n", want);
        close(fd);
        return 1;
    }
    printf("fixed: map=%p head=", (void *)p);
    for (int i = 0; i < 24; i++) {
        printf("%02x", p[i]);
    }
    printf("\n");
    int ok = p[2] == 0xda && p[3] == 0x27 && p[12] == 0x43 && p[13] == 0x6d
             && p[14] == 0x6e && p[15] == 0x44 && p[16] == 1;
    printf("fixed: magic=%d\n", ok);
    munmap(p, (size_t)st.st_size);
    close(fd);
    return ok ? 0 : 1;
}

int main(void) {
    int rc = probe("self");
    int fixed_rc = probe_fixed(0x90000000);
    pid_t child = fork();
    if (child == 0) {
        _exit(probe("child"));
    }
    int status = 0;
    waitpid(child, &status, 0);
    printf("child status=%d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -status);
    printf("TEST-ICU %s\n", (rc | fixed_rc) == 0 ? "OK" : "FAIL");
    return rc | fixed_rc;
}
