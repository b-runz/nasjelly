/* Raw usbfs diagnostic probe (plan-nas-ts119-usb-link §7 R8 triage).
 *
 * Discriminates, from the NAS side alone, between:
 *   A) gadget/daemon side not servicing the endpoints (tcd down, brownout)
 *      -> ep0 control works, bulk OUT rejected/stalled;
 *   B) a libusb/protocol-path issue on kernel 3.4 usbfs
 *      -> raw bulk OUT succeeds where nasjelly's exchange failed.
 *
 * Usage: usbfs-probe /dev/bus/usb/001/N [vendor-iface]
 * Builds with scripts/build-qnap-sysroot.sh artifacts:
 *   QNAP_SYSROOT=... scripts/qnap-armv5-clang.sh -Bbuild/toolchain-shim \
 *     -Lbuild/toolchain-shim -static scripts/usbfs-probe.c -o usbfs-probe
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/time.h>
#include <unistd.h>
#include <linux/usbdevice_fs.h>

static double now_ms(void)
{
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return tv.tv_sec * 1000.0 + tv.tv_usec / 1000.0;
}

int main(int argc, char **argv)
{
    const char *path = argc > 1 ? argv[1] : "/dev/bus/usb/001/006";
    unsigned int iface = argc > 2 ? (unsigned int)atoi(argv[2]) : 2;

    int fd = open(path, O_RDWR);
    if (fd < 0) { perror("open"); return 1; }
    printf("open %s ok\n", path);

    /* 1) ep0 control: GET_DEVICE_DESCRIPTOR (18 bytes) */
    unsigned char desc[18];
    struct usbdevfs_ctrltransfer ctrl = {
        .bRequestType = 0x80, .bRequest = 0x06, /* GET_DESCRIPTOR */
        .wValue = 0x0100,                        /* DEVICE */
        .wIndex = 0, .wLength = sizeof(desc), .timeout = 3000, .data = desc,
    };
    double t0 = now_ms();
    int r = ioctl(fd, USBDEVFS_CONTROL, &ctrl);
    printf("GET_DESCRIPTOR: rc=%d errno=%d (%.1f ms)", r, errno, now_ms() - t0);
    if (r == (int)sizeof(desc))
        printf("  vid=%04x pid=%04x", desc[8] | (desc[9] << 8), desc[10] | (desc[11] << 8));
    printf("\n");
    if (r != (int)sizeof(desc)) return 2;

    /* 2) SET_CONFIGURATION(1) — EBUSY here is fine (already configured) */
    unsigned int cfg = 1;
    r = ioctl(fd, USBDEVFS_SETCONFIGURATION, &cfg);
    printf("SET_CONFIGURATION(1): rc=%d errno=%d (%s)\n", r, errno,
           r == 0 ? "ok" : (errno == EBUSY ? "already configured?" : strerror(errno)));

    /* 3) CLAIMINTERFACE (takes the interface number) */
    r = ioctl(fd, USBDEVFS_CLAIMINTERFACE, &iface);
    printf("CLAIM_INTERFACE(%u): rc=%d errno=%d (%s)\n", iface, r, errno,
           r == 0 ? "ok" : strerror(errno));

    /* 4) Defensive CLEAR_HALT on both bulk eps */
    for (int ep = 0; ep < 2; ep++) {
        unsigned int e = ep ? 0x83u : 0x02u;
        ioctl(fd, USBDEVFS_CLEAR_HALT, &e);
    }
    printf("CLEAR_HALT 0x02/0x83 issued\n");

    /* 5) BULK OUT 8 bytes to 0x02 (3 s timeout) */
    unsigned char out[8] = { 'p','r','o','b','e',0,0,0 };
    struct usbdevfs_bulktransfer bo = { .ep = 0x02, .len = sizeof(out), .timeout = 3000, .data = out };
    t0 = now_ms();
    r = ioctl(fd, USBDEVFS_BULK, &bo);
    printf("BULK_OUT  ->0x02: rc=%d errno=%d (%.1f ms)%s\n", r, errno, now_ms() - t0,
           r < 0 ? strerror(errno) : (r == (int)sizeof(out) ? "  <-- sink accepted data" : ""));

    /* 6) BULK IN 64 bytes from 0x83 (3 s timeout; nothing should answer a
     *    bare probe, so ETIMEDOUT/EIO here is expected either way — what
     *    matters is that it differs from an immediate hard rejection) */
    unsigned char in[64];
    struct usbdevfs_bulktransfer bi = { .ep = 0x83, .len = sizeof(in), .timeout = 3000, .data = in };
    t0 = now_ms();
    r = ioctl(fd, USBDEVFS_BULK, &bi);
    printf("BULK_IN  <-0x83: rc=%d errno=%d (%.1f ms)%s\n", r, errno, now_ms() - t0,
           r > 0 ? "  <-- GOT DATA" : "");

    close(fd);
    return 0;
}