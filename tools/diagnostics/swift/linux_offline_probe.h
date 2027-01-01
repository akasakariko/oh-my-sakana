/* Build-only self-test run inside the actual Swift bootstrap confinement.
 * No connection or data read is ever attempted, even if isolation fails.
 */
#include <errno.h>
#include <fcntl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static int oms_bootstrap_socket_denied(void) {
    const int families[] = {AF_UNIX, AF_INET, AF_INET6};
    for (size_t i = 0; i < sizeof(families) / sizeof(families[0]); i++) {
        errno = 0;
        int fd = socket(families[i], SOCK_STREAM, 0);
        if (fd >= 0) { close(fd); return 0; }
        if (errno != EPERM) return 0;
    }
    int pair[2];
    errno = 0;
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0) {
        close(pair[0]); close(pair[1]); return 0;
    }
    return errno == EPERM;
}

static int oms_bootstrap_file_view(void) {
    // These are ordinary system paths which the isolated compiler must not
    // see. lstat checks absence without reading any contents.
    const char *absent[] = {"/etc/passwd", "/proc/self/status", "/dev/null",
                            "/usr/bin/sh", "/home", "/tmp"};
    struct stat metadata;
    for (size_t i = 0; i < sizeof(absent) / sizeof(absent[0]); i++) {
        errno = 0;
        if (lstat(absent[i], &metadata) == 0 || errno != ENOENT) return 0;
    }

    const char *outside = "/__oms_c_lsp_buffers/.oms-offline-proof";
    errno = 0;
    int fd = open(outside, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (fd >= 0) { close(fd); unlink(outside); return 0; }
    if (errno != EROFS) return 0;

    // The one permitted write location is the private new module cache.
    const char *inside = "/opt/oms/diagnostics/swift/1/build-cache/.oms-offline-proof";
    fd = open(inside, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (fd < 0) return 0;
    int closed = close(fd);
    return unlink(inside) == 0 && closed == 0;
}
