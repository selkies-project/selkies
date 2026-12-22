/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/* Preloaded into a server, caps SO_RCVBUF at the kernel's default net.core.rmem_max, whatever this
   host's is. Everything else goes to the kernel as it is. */
#define _GNU_SOURCE
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#define RMEM_MAX 212992

int setsockopt(int fd, int level, int name, const void *value, socklen_t len) {
    int capped = RMEM_MAX;
    if (level == SOL_SOCKET && name == SO_RCVBUF && len >= sizeof capped &&
        *(const int *)value > RMEM_MAX) {
        value = &capped;
        len = sizeof capped;
    }
    return (int)syscall(SYS_setsockopt, fd, level, name, value, len);
}
