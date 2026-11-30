/* Direct KMS probe for the Silver cont_splash backend.
 *
 * Opens /dev/dri/card0, asks the synthetic KMS for its one connector/mode,
 * allocates a dumb buffer, maps it, paints a test card, and sets the CRTC.
 * Run from Howl as: linuxrun /bin/drmkms
 */
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

/* musl declares ioctl's request as int, which sign-extends DRM's 0xC0...
 * numbers. Go through syscall() so the full 64-bit command reaches Silver. */
static int xioctl(int fd, unsigned long req, void *arg) {
    long r;
    do { r = syscall(SYS_ioctl, fd, req, arg); } while (r == -1 && errno == EINTR);
    return (int)r;
}

struct glyph { char c; uint8_t rows[7]; };

static const struct glyph font[] = {
    {' ', {0,0,0,0,0,0,0}},
    {'A', {14,17,17,31,17,17,17}},
    {'C', {14,17,16,16,16,17,14}},
    {'E', {31,16,16,30,16,16,31}},
    {'H', {17,17,17,31,17,17,17}},
    {'I', {14,4,4,4,4,4,14}},
    {'K', {17,18,20,24,20,18,17}},
    {'L', {16,16,16,16,16,16,31}},
    {'M', {17,27,21,21,17,17,17}},
    {'N', {17,25,25,21,19,19,17}},
    {'O', {14,17,17,17,17,17,14}},
    {'P', {30,17,17,30,16,16,16}},
    {'R', {30,17,17,30,20,18,17}},
    {'S', {15,16,16,14,1,1,30}},
    {'T', {31,4,4,4,4,4,4}},
    {'V', {17,17,17,17,17,10,4}},
    {'X', {17,17,10,4,10,17,17}},
    {'0', {14,17,19,21,25,17,14}},
    {'1', {4,12,4,4,4,4,14}},
    {'2', {14,17,1,2,4,8,31}},
    {'5', {31,16,30,1,1,17,14}},
    {'6', {6,8,16,30,17,17,14}},
    {'7', {31,1,2,4,8,8,8}},
    {'_', {0,0,0,0,0,0,31}},
};

static const uint8_t *glyph(char c) {
    for (unsigned i = 0; i < sizeof(font) / sizeof(font[0]); i++)
        if (font[i].c == c) return font[i].rows;
    return font[0].rows;
}

static void text(uint32_t *px, int pitch, int w, int h, int x, int y,
                 const char *s, int scale, uint32_t color) {
    for (; *s; s++, x += 6 * scale) {
        const uint8_t *g = glyph(*s);
        for (int row = 0; row < 7; row++)
            for (int col = 0; col < 5; col++)
                if (g[row] & (1u << (4 - col)))
                    for (int dy = 0; dy < scale; dy++)
                        for (int dx = 0; dx < scale; dx++) {
                            int xx = x + col * scale + dx;
                            int yy = y + row * scale + dy;
                            if (xx >= 0 && xx < w && yy >= 0 && yy < h)
                                px[yy * pitch + xx] = color;
                        }
    }
}

int main(void) {
    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd < 0) { perror("open card0"); return 1; }

    uint32_t crtcs[8] = {0}, conns[8] = {0}, encs[8] = {0};
    struct drm_mode_card_res res;
    memset(&res, 0, sizeof(res));
    res.crtc_id_ptr = (uint64_t)(uintptr_t)crtcs;
    res.count_crtcs = 8;
    res.connector_id_ptr = (uint64_t)(uintptr_t)conns;
    res.count_connectors = 8;
    res.encoder_id_ptr = (uint64_t)(uintptr_t)encs;
    res.count_encoders = 8;
    printf("KMS req=%lx res=%zu fd=%d\n",
           (unsigned long)DRM_IOCTL_MODE_GETRESOURCES, sizeof(res), fd);
    if (xioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &res) < 0) {
        printf("GETRESOURCES errno=%d\n", errno);
        perror("GETRESOURCES"); return 2;
    }
    printf("KMS card=%u crtcs=%u connectors=%u %ux%u..%ux%u\n",
           res.count_fbs, res.count_crtcs, res.count_connectors,
           res.min_width, res.min_height, res.max_width, res.max_height);
    if (res.count_crtcs < 1 || res.count_connectors < 1) return 3;

    struct drm_mode_modeinfo mode;
    memset(&mode, 0, sizeof(mode));
    struct drm_mode_get_connector conn;
    memset(&conn, 0, sizeof(conn));
    conn.connector_id = conns[0];
    conn.modes_ptr = (uint64_t)(uintptr_t)&mode;
    conn.count_modes = 1;
    conn.encoders_ptr = (uint64_t)(uintptr_t)encs;
    conn.count_encoders = 1;
    if (xioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &conn) < 0) {
        perror("GETCONNECTOR"); return 4;
    }
    if (conn.count_modes < 1 || mode.hdisplay == 0 || mode.vdisplay == 0) {
        printf("no mode (connected=%u count=%u)\n", conn.connection, conn.count_modes);
        return 5;
    }
    printf("KMS mode=%s %ux%u clock=%u\n", mode.name,
           mode.hdisplay, mode.vdisplay, mode.clock);

    struct drm_mode_create_dumb dumb;
    memset(&dumb, 0, sizeof(dumb));
    dumb.width = mode.hdisplay;
    dumb.height = mode.vdisplay;
    dumb.bpp = 32;
    if (xioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &dumb) < 0) {
        perror("CREATE_DUMB"); return 6;
    }
    printf("KMS dumb handle=%u pitch=%u size=%llu\n", dumb.handle, dumb.pitch,
           (unsigned long long)dumb.size);

    struct drm_mode_map_dumb map;
    memset(&map, 0, sizeof(map));
    map.handle = dumb.handle;
    if (xioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &map) < 0) {
        perror("MAP_DUMB"); return 7;
    }
    uint32_t *px = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_SHARED,
                        fd, map.offset);
    if (px == MAP_FAILED) { perror("mmap"); return 8; }

    const int w = mode.hdisplay, h = mode.vdisplay, pitch = dumb.pitch / 4;
    for (int y = 0; y < h; y++) {
        uint32_t c = 0xff0b1020u + (uint32_t)(y * 16 / (h ? h : 1)) * 0x00010101u;
        for (int x = 0; x < w; x++) px[y * pitch + x] = c;
    }
    /* Border, title, and resolutions: easy to recognise in a photo. */
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++)
            if (x < 12 || x >= w - 12 || y < 12 || y >= h - 12)
                px[y * pitch + x] = 0xffffffffu;

    int ts = w / 96; if (ts < 6) ts = 6;
    text(px, pitch, w, h, (w - 6 * 6 * ts) / 2, h / 4,
         "SILVER", ts, 0xffffffffu);
    text(px, pitch, w, h, (w - 10 * 6 * ts) / 2, h / 2,
         "CONT_SPLASH", ts, 0xff50e0ffu);
    char buf[64];
    snprintf(buf, sizeof(buf), "%dX%d", w, h);
    text(px, pitch, w, h, (w - (int)strlen(buf) * 6 * ts) / 2,
         h / 2 + 9 * ts, buf, ts, 0xffffc040u);
    text(px, pitch, w, h, (w - 6 * 6 * ts) / 2, h / 2 + 18 * ts,
         "KMS OK", ts, 0xff70ff90u);

    struct drm_mode_fb_cmd fb;
    memset(&fb, 0, sizeof(fb));
    fb.width = w; fb.height = h; fb.pitch = dumb.pitch; fb.bpp = 32;
    fb.depth = 24; fb.handle = dumb.handle;
    if (xioctl(fd, DRM_IOCTL_MODE_ADDFB, &fb) < 0) {
        perror("ADDFB"); return 9;
    }

    struct drm_mode_crtc crtc;
    memset(&crtc, 0, sizeof(crtc));
    crtc.crtc_id = crtcs[0];
    crtc.fb_id = fb.fb_id;
    crtc.set_connectors_ptr = (uint64_t)(uintptr_t)&conns[0];
    crtc.count_connectors = 1;
    crtc.mode = mode;
    crtc.mode_valid = 1;
    if (xioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc) < 0) {
        perror("SETCRTC"); return 10;
    }
    printf("KMS SETCRTC ok fb=%u -> %s; waiting\n", fb.fb_id, conn.connector_id ? "connector" : "?");
    fflush(stdout);

    /* Repaint a moving marker through repeated SETCRTC calls. The fog backend
     * copies every commit into cont_splash, so this proves live flips. */
    for (int i = 0; i < 20; i++) {
        int bx = (i * (w - 80)) / 19;
        for (int y = h - 120; y < h - 60; y++)
            for (int x = 0; x < w; x++)
                if (x < 12 || x >= w - 12 || y < 12 || y >= h - 12)
                    px[y * pitch + x] = 0xffffffffu;
                else
                    px[y * pitch + x] = 0xff0b1020u;
        for (int y = h - 120; y < h - 60; y++)
            for (int x = bx; x < bx + 80; x++)
                px[y * pitch + x] = (i & 1) ? 0xff50e0ffu : 0xffffc040u;
        if (xioctl(fd, DRM_IOCTL_MODE_SETCRTC, &crtc) < 0) {
            perror("SETCRTC repeat"); break;
        }
        printf("KMS flip %d\n", i + 1);
        fflush(stdout);
        sleep(1);
    }
    printf("KMS DONE\n");
    return 0;
}
