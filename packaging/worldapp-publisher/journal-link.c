// Socket-activated link broker. systemd opens the two host directories on the
// same mount. The validating worker stays in its own read/write mount sandbox.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static uint64_t number(const unsigned char *p) {
    uint64_t value = 0;
    for (size_t i = 0; i < 8; i++) value = value * 256 + p[i];
    return value;
}

static int publish_link(int *connection) {
    if (prctl(PR_SET_DUMPABLE, 0) < 0) return errno;
    const char *count = getenv("LISTEN_FDS");
    char *names = getenv("LISTEN_FDNAMES");
    int data = -1, views = -1;
    if (!count || !names || strcmp(count, "3")) {
        dprintf(STDERR_FILENO, "unexpected socket activation descriptor count: %s\n",
                count ? count : "unset");
        return EINVAL;
    }
    char *save = NULL;
    int fd = 3;
    for (char *name = strtok_r(names, ":", &save); name;
         name = strtok_r(NULL, ":", &save), fd++) {
        if (!strcmp(name, "connection")) *connection = fd;
        if (!strcmp(name, "kala-data")) data = fd;
        if (!strcmp(name, "worldapp-views")) views = fd;
    }
    if (fd != 6 || *connection < 0 || data < 0 || views < 0) return EINVAL;

    struct ucred peer;
    socklen_t len = sizeof(peer);
    if (getsockopt(*connection, SOL_SOCKET, SO_PEERCRED, &peer, &len) < 0) return errno;
    if (peer.uid != geteuid()) return EPERM;
    unsigned char request[32];
    if (recv(*connection, request, sizeof(request), MSG_WAITALL) != sizeof(request)) return EPROTO;

    char file[41] = "wa_";
    const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < 16; i++) {
        file[3 + 2*i] = hex[request[i] >> 4];
        file[4 + 2*i] = hex[request[i] & 15];
    }
    memcpy(file + 35, ".kala", 6);

    struct stat src, dst;
    if (fstatat(data, file, &src, AT_SYMLINK_NOFOLLOW) < 0) return errno;
    if (!S_ISREG(src.st_mode) || src.st_uid != geteuid() || (src.st_mode & 07777) != 0640
        || (uint64_t)src.st_dev != number(request + 16)
        || (uint64_t)src.st_ino != number(request + 24)) return ESTALE;
    if (linkat(data, file, views, file, 0) < 0 && errno != EEXIST) return errno;
    if (fstatat(views, file, &dst, AT_SYMLINK_NOFOLLOW) < 0) return errno;
    if (src.st_dev != dst.st_dev || src.st_ino != dst.st_ino) return EEXIST;
    return fsync(views) < 0 ? errno : 0;
}

int main(void) {
    int connection = -1;
    int err = publish_link(&connection);
    if (err) dprintf(STDERR_FILENO, "journal link failed: errno=%d\n", err);
    char reply = err ? 'E' : 'K';
    return connection >= 0 && send(connection, &reply, 1, MSG_NOSIGNAL) == 1 && !err ? 0 : 1;
}
