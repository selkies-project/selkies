/*
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
*/

/*
    Selkies Input Interposer

    An LD_PRELOAD library that redirects /dev/input/jsN and /dev/input/eventN
    access onto Unix domain sockets served by the Selkies backend, so gamepad
    input forwarded from the browser reaches unmodified applications without a
    kernel device. Four js nodes and four evdev nodes (event1000..event1003,
    numbered clear of real devices) map to "selkies_<sysname>.sock" in the
    socket directory (SELKIES_JS_SOCKET_PATH, else XDG_RUNTIME_DIR, else this
    user's own /tmp/selkies-<euid>), which must match the backend's
    js_socket_path.

    Every open() of a device gets its own socket connection, so each handle is
    a distinct fd as POSIX requires, O_NONBLOCK applies per handle, and every
    handle receives every event (the server broadcasts per device). The fd
    handed to the application is the connected socket itself, so poll/select/
    epoll/dup work with no interception. Every libc spelling of open and read
    is hooked, the _FORTIFY_SOURCE entry points (__open_2, __openat64_2,
    __read_chk, ...) included: a clang-built binary such as Chromium reaches
    only those, and a hook set that stops at open()/open64() leaves the
    browser opening the kernel node the container does not have.

    On connect the server sends one js_config_t (identity, button and axis
    maps), then the client answers with a one-byte architecture specifier
    (sizeof(long)) and the server streams struct js_event or struct
    input_event records. read() only ever delivers whole events: a short
    consume would desync the SOCK_STREAM for every later read, so partially
    drained events are stashed per handle and completed on the next call.

    The hooks cover every fd in the process, so their cost and their locking
    are kept off the fds that are not pads. Each hook reads an atomic count of
    open handles (and of shadow inotify watches) before touching a table, and
    goes straight to libc while it is zero. The table locks are recursive: a
    signal handler that reads or closes runs on whichever thread the signal
    lands on, possibly one inside a lookup, and must be able to re-enter it.

    Force feedback is a memless pad's (xpad's): the handle keeps the effects
    uploaded through it, and a play, stop, or gain written to it goes to the
    server as a 16-byte record on the same socket, the direction the event
    stream leaves free; the server mixes and relays them to the browser.

    Device identity (name, VID/PID, uniq) answered through the ioctls is hard
    coded to the same values the sibling fake-udev library publishes, so udev,
    joydev, and evdev consumers agree on one device. stat()/fstat() families
    forge a character device with major 13 and the node's index as minor,
    which SDL uses to dedupe devices, and /dev/input listings (readdir/scandir)
    gain the evdev nodes whose sockets are currently bound, for scanners that
    bypass libudev. JS_LOG in the environment enables stderr diagnostics.
*/

#define _GNU_SOURCE
#define _LARGEFILE64_SOURCE 1
#include <dlfcn.h>
#include <stdio.h>
#include <stdarg.h>
#include <fcntl.h>
#include <string.h>
#include <stdint.h>
#include <limits.h>
#include <stdlib.h>
#include <stddef.h>
#include <sys/socket.h>
#include <arpa/inet.h>
#include <sys/un.h>
#include <sys/ioctl.h>
#include <linux/ioctl.h>
#include <sys/epoll.h>
#include <poll.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <errno.h>
#include <time.h>
#include <dirent.h>
#include <sys/inotify.h>
#include <linux/joystick.h>
#include <linux/input.h>
#include <linux/input-event-codes.h>
#include <linux/uinput.h>
#include <pthread.h>
#include <stdatomic.h>

/* Only glibc has separate large-file entry points. musl's off_t is always 64-bit
 * and its headers alias the names (`#define stat64 stat`), so defining stat64()
 * there would redefine the plain stat() interposer. */
#if defined(_LARGEFILE64_SOURCE) && defined(__GLIBC__)
#define SJI_LFS64 1
#endif

/* We interpose libc entry points whose `pathname` is __nonnull, but a real caller
 * can pass NULL and our `if (pathname)` guards forward it for the real EFAULT.
 * The guards are intentional, so silence the false-positive -Wnonnull-compare. */
#pragma GCC diagnostic ignored "-Wnonnull-compare"

/* O_TMPFILE carries a mode argument like O_CREAT; NEEDS_MODE tells the open
 * wrappers when to pull it from the varargs. */
#ifndef O_TMPFILE
#define __O_TMPFILE     020000000
#define O_TMPFILE       (__O_TMPFILE | O_DIRECTORY)
#endif
#define NEEDS_MODE(flags) (((flags) & O_CREAT) || (((flags) & O_TMPFILE) == O_TMPFILE))

/* glibc declares ioctl's request as unsigned long, musl as int. */
#ifdef __GLIBC__
typedef unsigned long ioctl_request_t;
#else
typedef int ioctl_request_t;
#endif

#define SOCKET_CONNECT_TIMEOUT_MS 250
/* Bounds the config wait inside the intercepted open(), so a connected-but-silent
 * peer cannot hang the opening thread. */
#define SOCKET_CONFIG_READ_TIMEOUT_MS 5000

#define JS0_DEVICE_PATH "/dev/input/js0"
#define JS0_SOCKET_NAME "selkies_js0.sock"
#define JS1_DEVICE_PATH "/dev/input/js1"
#define JS1_SOCKET_NAME "selkies_js1.sock"
#define JS2_DEVICE_PATH "/dev/input/js2"
#define JS2_SOCKET_NAME "selkies_js2.sock"
#define JS3_DEVICE_PATH "/dev/input/js3"
#define JS3_SOCKET_NAME "selkies_js3.sock"
#define NUM_JS_INTERPOSERS 4

#define EV0_DEVICE_PATH "/dev/input/event1000"
#define EV0_SOCKET_NAME "selkies_event1000.sock"
#define EV1_DEVICE_PATH "/dev/input/event1001"
#define EV1_SOCKET_NAME "selkies_event1001.sock"
#define EV2_DEVICE_PATH "/dev/input/event1002"
#define EV2_SOCKET_NAME "selkies_event1002.sock"
#define EV3_DEVICE_PATH "/dev/input/event1003"
#define EV3_SOCKET_NAME "selkies_event1003.sock"
#define NUM_EV_INTERPOSERS 4
#define SOCKET_DIR_FALLBACK "/tmp/selkies-%u"

#define NUM_INTERPOSERS() (NUM_JS_INTERPOSERS + NUM_EV_INTERPOSERS)

/* Identity answered by the ioctls; must match the fake-udev definitions. */
#define FAKE_UDEV_DEVICE_NAME "Microsoft X-Box 360 pad"
#define FAKE_UDEV_VENDOR_ID   0x045e
#define FAKE_UDEV_PRODUCT_ID  0x028e
#define FAKE_UDEV_VERSION_ID  0x0114
#define FAKE_UDEV_BUS_TYPE    BUS_USB

static int g_sji_log_enabled = 0;

#define SJI_LOG_LEVEL_DEBUG "[DEBUG]"
#define SJI_LOG_LEVEL_INFO  "[INFO]"
#define SJI_LOG_LEVEL_WARN  "[WARN]"
#define SJI_LOG_LEVEL_ERROR "[ERROR]"

/* Real libc entry points, resolved with dlsym(RTLD_NEXT) by the constructor. */
static int (*real_open)(const char *pathname, int flags, ...) = NULL;
static int (*real_open64)(const char *pathname, int flags, ...) = NULL;
static int (*real_openat)(int dirfd, const char *pathname, int flags, ...) = NULL;
static int (*real_openat64)(int dirfd, const char *pathname, int flags, ...) = NULL;
/* glibc's _FORTIFY_SOURCE headers route a two-argument open() (no mode) to
 * these checked entry points instead of open(): always under clang since
 * glibc 2.35, and under gcc when the flags are not a compile-time constant.
 * Chromium and Electron are built that way, so a browser that only ever
 * calls open(path, O_RDONLY|O_NONBLOCK) never reaches open() above. */
#ifdef __GLIBC__
static int (*real___open_2)(const char *file, int oflag) = NULL;
static int (*real___open64_2)(const char *file, int oflag) = NULL;
static int (*real___openat_2)(int dirfd, const char *file, int oflag) = NULL;
static int (*real___openat64_2)(int dirfd, const char *file, int oflag) = NULL;
static ssize_t (*real___read_chk)(int fd, void *buf, size_t nbytes, size_t buflen) = NULL;
#endif
static int (*real_ioctl)(int fd, ioctl_request_t request, ...) = NULL;
static int (*real_epoll_ctl)(int epfd, int op, int fd, struct epoll_event *event) = NULL;
static int (*real_close)(int fd) = NULL;
static ssize_t (*real_read)(int fd, void *buf, size_t count) = NULL;
static ssize_t (*real_write)(int fd, const void *buf, size_t count) = NULL;
static int (*real_access)(const char *pathname, int mode) = NULL;
static int (*real_fstat)(int fd, struct stat *buf) = NULL;
static int (*real_stat)(const char *pathname, struct stat *buf) = NULL;
static int (*real_lstat)(const char *pathname, struct stat *buf) = NULL;
#ifdef SJI_LFS64
static int (*real_stat64)(const char *pathname, struct stat64 *buf) = NULL;
static int (*real_lstat64)(const char *pathname, struct stat64 *buf) = NULL;
static int (*real_fstat64)(int fd, struct stat64 *buf) = NULL;
#endif
/* Pre-2.33 glibc lowers stat()/fstat()/lstat() at compile time to these versioned
 * __*xstat symbols (with a leading struct-version int), so binaries built against
 * old glibc -- Wine/Lutris/Steam runtimes and 32-bit builds -- never reach the
 * stat() wrappers above. Interpose the versioned entry points too. */
#ifdef __GLIBC__
static int (*real___xstat)(int ver, const char *pathname, struct stat *buf) = NULL;
static int (*real___lxstat)(int ver, const char *pathname, struct stat *buf) = NULL;
static int (*real___fxstat)(int ver, int fd, struct stat *buf) = NULL;
static int (*real___xstat64)(int ver, const char *pathname, struct stat64 *buf) = NULL;
static int (*real___lxstat64)(int ver, const char *pathname, struct stat64 *buf) = NULL;
static int (*real___fxstat64)(int ver, int fd, struct stat64 *buf) = NULL;
#endif
/* Directory listing: apps that scan /dev/input directly instead of asking
 * libudev (SDL with udev disabled or a sandbox build, GLFW, evtest) find the
 * gamepads only if the evdev nodes appear in the enumeration. */
static DIR *(*real_opendir)(const char *name) = NULL;
static struct dirent *(*real_readdir)(DIR *dirp) = NULL;
static int (*real_closedir)(DIR *dirp) = NULL;
static int (*real_scandir)(const char *dirp, struct dirent ***namelist,
                           int (*filter)(const struct dirent *),
                           int (*compar)(const struct dirent **, const struct dirent **)) = NULL;
#ifdef SJI_LFS64
static struct dirent64 *(*real_readdir64)(DIR *dirp) = NULL;
static int (*real_scandir64)(const char *dirp, struct dirent64 ***namelist,
                             int (*filter)(const struct dirent64 *),
                             int (*compar)(const struct dirent64 **, const struct dirent64 **)) = NULL;
#endif
static int (*real_inotify_add_watch)(int fd, const char *pathname, uint32_t mask) = NULL;
static int (*real_inotify_rm_watch)(int fd, int wd) = NULL;

static void sji_logging_init() {
    if (getenv("JS_LOG") != NULL) {
        g_sji_log_enabled = 1;
    }
}

/**
 * Writes one timestamped, level-tagged line to stderr through real_write (never
 * the interposed write) when logging is enabled.
 */
static void interposer_log(const char *level, const char *func_name, int line_num, const char *format, ...) {
    if (!g_sji_log_enabled) {
        return;
    }

    if (real_write == NULL) {
        return;
    }

    char buffer[2048];
    size_t current_pos = 0;
    ssize_t written_bytes_count;
    int printed_len;

    printed_len = snprintf(buffer + current_pos, sizeof(buffer) - current_pos, "[%lu]", (unsigned long)time(NULL));
    if (printed_len > 0) {
        current_pos += ((size_t)printed_len < (sizeof(buffer) - current_pos)) ? (size_t)printed_len : (sizeof(buffer) - current_pos - 1);
    }

    if (current_pos < sizeof(buffer) - 1) {
        printed_len = snprintf(buffer + current_pos, sizeof(buffer) - current_pos,
                                "[SJI]%s[%s:%d] ", level, func_name, line_num);
        if (printed_len > 0) {
            current_pos += ((size_t)printed_len < (sizeof(buffer) - current_pos)) ? (size_t)printed_len : (sizeof(buffer) - current_pos - 1);
        }
    }

    if (current_pos < sizeof(buffer) - 1) {
        va_list argp;
        va_start(argp, format);
        printed_len = vsnprintf(buffer + current_pos, sizeof(buffer) - current_pos, format, argp);
        va_end(argp);
        if (printed_len > 0) {
            current_pos += ((size_t)printed_len < (sizeof(buffer) - current_pos)) ? (size_t)printed_len : (sizeof(buffer) - current_pos - 1);
        }
    }

    if (current_pos < sizeof(buffer) - 1) {
        buffer[current_pos++] = '\n';
    } else if (current_pos < sizeof(buffer)) {
        buffer[sizeof(buffer) - 1] = '\n';
        current_pos = sizeof(buffer);
    } else {
         buffer[sizeof(buffer) - 1] = '\n';
         current_pos = sizeof(buffer);
    }

    buffer[ (current_pos < sizeof(buffer)) ? current_pos : (sizeof(buffer)-1) ] = '\0';

    size_t len_to_write = (current_pos < sizeof(buffer)) ? current_pos : (sizeof(buffer)-1);
    if(len_to_write > 0 && buffer[len_to_write-1] != '\n' && len_to_write < sizeof(buffer)-1) {
         buffer[len_to_write++] = '\n';
    }

    if (len_to_write > 0) {
        written_bytes_count = real_write(STDERR_FILENO, buffer, len_to_write);
        if (written_bytes_count < 0) {
        }
    }
}

#define sji_log_debug(...) interposer_log(SJI_LOG_LEVEL_DEBUG, __func__, __LINE__, __VA_ARGS__)
#define sji_log_info(...)  interposer_log(SJI_LOG_LEVEL_INFO,  __func__, __LINE__, __VA_ARGS__)
#define sji_log_warn(...)  interposer_log(SJI_LOG_LEVEL_WARN,  __func__, __LINE__, __VA_ARGS__)
#define sji_log_error(...) interposer_log(SJI_LOG_LEVEL_ERROR, __func__, __LINE__, __VA_ARGS__)

static int real_func_missing(const char *name) {
    sji_log_error("Failed to load real '%s': %s. Interposer functionality may be compromised.", name, dlerror());
    return -1;
}

/* Resolves `name` with dlsym(RTLD_NEXT) into the typed pointer *pp unless already
 * set. Returns 0, or -1 when dlsym fails. */
#define load_real_func(pp, name) \
    ((*(pp) != NULL || (*(pp) = (__typeof__(*(pp)))dlsym(RTLD_NEXT, (name))) != NULL) ? 0 : real_func_missing(name))

/* Opaque JSIOCSCORR/JSIOCGCORR payload, stored and returned verbatim. */
typedef struct js_corr js_corr_t;

#define CONTROLLER_NAME_MAX_LEN 255
#define INTERPOSER_MAX_BTNS 512
#define INTERPOSER_MAX_AXES 64

/**
 * Device configuration the server sends first on every connection; layout and
 * size must match the server's byte for byte. btn_map and axes_map map logical
 * button and axis indices to evdev key and abs codes.
 */
typedef struct {
    char name[CONTROLLER_NAME_MAX_LEN];
    uint16_t vendor;
    uint16_t product;
    uint16_t version;
    uint16_t num_btns;
    uint16_t num_axes;
    uint16_t btn_map[INTERPOSER_MAX_BTNS];
    uint8_t axes_map[INTERPOSER_MAX_AXES];
    uint8_t final_alignment_padding[6];
} js_config_t;

/* Socket connections per device; real applications hold one handle (two briefly
 * when an enumeration pass overlaps use). Opens beyond this fail with EMFILE. */
#define SJI_MAX_HANDLES_PER_DEVICE 16

/* Largest event read in one go (input_event > js_event); bounds the partial stash. */
#define SJI_MAX_EVENT_SIZE (sizeof(struct input_event))

/* Force-feedback effects one evdev handle may hold at once: what the kernel's
 * memless pads (xpad among them) take. */
#define SJI_FF_EFFECTS 16

/**
 * One application open() handle: its own socket connection (fd) and open()
 * flags. `partial` holds the leading bytes of an event a non-blocking read
 * dequeued but could not complete within its budget: recv() removed them from
 * the kernel buffer, so they cannot be re-peeked and are prepended on this
 * handle's next read(). `ff` holds the force-feedback effects uploaded through
 * this handle, as the kernel keeps them per open file, `ff_used` which are
 * live, and `ff_unheard` is set while its records cannot be sent
 * (sji_ff_send). Accessed only under interposers_mutex.
 */
typedef struct {
    int fd;
    int open_flags;
    unsigned char partial[SJI_MAX_EVENT_SIZE];
    size_t partial_len;
    struct ff_effect ff[SJI_FF_EFFECTS];
    uint16_t ff_used;
    int ff_unheard;
} sji_handle_t;

/**
 * A force-feedback request an evdev handle sends the backend over its own
 * socket, the one direction the event stream leaves free: play (an effect's
 * rumble magnitudes as the kernel's memless pads resolve them, its replay
 * length and delay in ms, and the repeat count; a count of 0 stops it), stop
 * (an effect erased), or gain (`count` carries it, 0 to 0xffff).
 */
typedef struct {
    uint8_t kind;
    uint8_t reserved;
    int16_t id;
    uint16_t strong;
    uint16_t weak;
    uint16_t length_ms;
    uint16_t delay_ms;
    uint16_t count;
    uint16_t reserved2;
} sji_ff_record_t;
_Static_assert(sizeof(sji_ff_record_t) == 16, "the backend reads force-feedback records as 16 bytes");

#define SJI_FF_PLAY 1
#define SJI_FF_STOP 2
#define SJI_FF_GAIN 3

/**
 * One interposed device: its type (DEV_TYPE_JS/DEV_TYPE_EV), device path, socket
 * path, and the table of outstanding open() handles. handle_count is statically
 * zero, so fd lookups match nothing before the first open() even when an
 * intercepted call runs before the constructor. corr is device-global like the
 * kernel joystick driver's correction state; js_config is the server's
 * per-device configuration, identical on every connection and refreshed by
 * each successful open().
 */
typedef struct {
    uint8_t type;
    char open_dev_name[255];
    char socket_path[255];
    sji_handle_t handles[SJI_MAX_HANDLES_PER_DEVICE];
    int handle_count;
    js_corr_t corr;
    js_config_t js_config;
} js_interposer_t;

#define DEV_TYPE_JS 0
#define DEV_TYPE_EV 1

/* EVIOCGABS ranges: sticks and triggers, and the HAT/D-pad axes. */
#define ABS_AXIS_MIN_DEFAULT -32767
#define ABS_AXIS_MAX_DEFAULT 32767
#define ABS_HAT_MIN_DEFAULT -1
#define ABS_HAT_MAX_DEFAULT 1

static js_interposer_t interposers[NUM_INTERPOSERS()] = {
    { .type = DEV_TYPE_JS, .open_dev_name = JS0_DEVICE_PATH, .socket_path = JS0_SOCKET_NAME },
    { .type = DEV_TYPE_JS, .open_dev_name = JS1_DEVICE_PATH, .socket_path = JS1_SOCKET_NAME },
    { .type = DEV_TYPE_JS, .open_dev_name = JS2_DEVICE_PATH, .socket_path = JS2_SOCKET_NAME },
    { .type = DEV_TYPE_JS, .open_dev_name = JS3_DEVICE_PATH, .socket_path = JS3_SOCKET_NAME },
    { .type = DEV_TYPE_EV, .open_dev_name = EV0_DEVICE_PATH, .socket_path = EV0_SOCKET_NAME },
    { .type = DEV_TYPE_EV, .open_dev_name = EV1_DEVICE_PATH, .socket_path = EV1_SOCKET_NAME },
    { .type = DEV_TYPE_EV, .open_dev_name = EV2_DEVICE_PATH, .socket_path = EV2_SOCKET_NAME },
    { .type = DEV_TYPE_EV, .open_dev_name = EV3_DEVICE_PATH, .socket_path = EV3_SOCKET_NAME },
};

/**
 * Guards the interposers[] handle tables. Hosts are multithreaded (SDL runs
 * joystick handling on its own thread), so fd lookups and the open/close
 * transitions are serialized against torn js_config and use of a handle another
 * thread is retiring. The lock covers only the brief lookups and transitions,
 * never blocking socket I/O: the event recv() in read() and the connect/config
 * read in open() run unlocked, and open() publishes its private fd into the
 * table only once fully configured, so lookups never see a half-built handle.
 */
static pthread_mutex_t interposers_mutex = PTHREAD_MUTEX_INITIALIZER;

/**
 * Open handles across every slot. The fd-based hooks read it before taking
 * interposers_mutex and go straight to libc while it is zero, which it is in
 * every process that never opens a fake device: those hooks are then free of
 * the lock, and a signal handler that reads or closes while another call of
 * this thread holds the lock cannot deadlock the process. Once a device is
 * open the same case is covered by the lock being recursive.
 */
static atomic_int interposed_handles_open = 0;

static inline int no_interposed_handles(void) {
    return atomic_load_explicit(&interposed_handles_open, memory_order_acquire) == 0;
}

/**
 * The slot owning application fd `fd`, or NULL when it is not interposed.
 * Caller holds interposers_mutex. The optional outputs receive the handle's
 * open() flags and its index in the slot's handles[].
 */
static js_interposer_t *find_interposer_for_fd_locked(int fd, int *open_flags_out, int *handle_idx_out) {
    if (fd < 0) {
        return NULL;
    }
    for (size_t i = 0; i < NUM_INTERPOSERS(); i++) {
        for (int h = 0; h < interposers[i].handle_count; h++) {
            if (interposers[i].handles[h].fd == fd) {
                if (open_flags_out != NULL) {
                    *open_flags_out = interposers[i].handles[h].open_flags;
                }
                if (handle_idx_out != NULL) {
                    *handle_idx_out = h;
                }
                return &interposers[i];
            }
        }
    }
    return NULL;
}

/**
 * Sends one force-feedback record on a handle's socket. A record is 16 bytes of
 * a stream the backend reads in 16-byte steps, so a send cut short by a full
 * buffer is finished rather than dropped halfway. A buffer that stays full is
 * a backend that is not reading: the record is dropped after 100 ms, and until
 * a send goes through again, later ones are dropped at once rather than
 * holding the game up on every rumble.
 */
static void sji_ff_send(int fd, const sji_ff_record_t *rec) {
    int h = -1, patient = 0;
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *it = find_interposer_for_fd_locked(fd, NULL, &h);
    if (it != NULL && h >= 0) patient = !it->handles[h].ff_unheard;
    pthread_mutex_unlock(&interposers_mutex);
    const char *p = (const char *)rec;
    size_t left = sizeof(*rec);
    while (left > 0) {
        ssize_t n = send(fd, p, left, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) {
            p += n;
            left -= (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) && (patient || left < sizeof(*rec))) {
            struct pollfd pfd = { .fd = fd, .events = POLLOUT };
            if (poll(&pfd, 1, 100) > 0) continue;
        }
        if (left < sizeof(*rec)) {
            sji_log_error("FF: record for fd %d cut short after %zu bytes; the stream is out of step.",
                          fd, sizeof(*rec) - left);
        } else if (patient) {
            sji_log_warn("FF: record for fd %d dropped, the backend not reading: %s",
                         fd, n < 0 ? strerror(errno) : "no progress");
        }
        break;
    }
    int unheard = left > 0;
    if (unheard == patient) {
        pthread_mutex_lock(&interposers_mutex);
        it = find_interposer_for_fd_locked(fd, NULL, &h);
        if (it != NULL && h >= 0) it->handles[h].ff_unheard = unheard;
        pthread_mutex_unlock(&interposers_mutex);
    }
}

/**
 * The motor magnitudes an effect plays at, as the kernel's memless pads
 * resolve them: a rumble effect names its two, and a periodic one drives both
 * at its magnitude, scaled from 0x7fff to 0xffff.
 */
static void sji_ff_magnitudes(const struct ff_effect *e, uint16_t *strong, uint16_t *weak) {
    if (e->type == FF_RUMBLE) {
        *strong = e->u.rumble.strong_magnitude;
        *weak = e->u.rumble.weak_magnitude;
        return;
    }
    int m = abs((int)e->u.periodic.magnitude) * 2;
    *strong = *weak = (uint16_t)(m > 0xffff ? 0xffff : m);
}

/**
 * EVIOCSFF: keeps the effect on the handle, as the kernel keeps effects per
 * open file, a new one (id -1) taking the first free id. Rumble and the
 * periodic waveforms a memless pad plays as rumble are taken; anything else
 * is EINVAL, as on such a pad.
 */
static int sji_ff_upload(int fd, struct ff_effect *e) {
    if (e->type != FF_RUMBLE &&
        !(e->type == FF_PERIODIC && (e->u.periodic.waveform == FF_SQUARE ||
                                     e->u.periodic.waveform == FF_TRIANGLE ||
                                     e->u.periodic.waveform == FF_SINE))) {
        errno = EINVAL;
        return -1;
    }
    int ret = 0, h = -1;
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *it = find_interposer_for_fd_locked(fd, NULL, &h);
    if (it == NULL || h < 0) {
        errno = EBADF;
        ret = -1;
    } else {
        sji_handle_t *hd = &it->handles[h];
        int id = e->id;
        if (id == -1) {
            for (id = 0; id < SJI_FF_EFFECTS && (hd->ff_used & (1u << id)); id++) {}
            if (id == SJI_FF_EFFECTS) {
                errno = ENOSPC;
                ret = -1;
            }
        } else if (id < 0 || id >= SJI_FF_EFFECTS || !(hd->ff_used & (1u << id))) {
            errno = EINVAL;
            ret = -1;
        }
        if (ret == 0) {
            e->id = (int16_t)id;
            hd->ff[id] = *e;
            hd->ff_used |= (uint16_t)(1u << id);
        }
    }
    pthread_mutex_unlock(&interposers_mutex);
    return ret;
}

/** EVIOCRMFF: forgets the handle's effect, stopping it if it plays. */
static int sji_ff_erase(int fd, int id) {
    int ret = 0, h = -1;
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *it = find_interposer_for_fd_locked(fd, NULL, &h);
    if (it == NULL || h < 0) {
        errno = EBADF;
        ret = -1;
    } else if (id < 0 || id >= SJI_FF_EFFECTS || !(it->handles[h].ff_used & (1u << id))) {
        errno = EINVAL;
        ret = -1;
    } else {
        it->handles[h].ff_used &= (uint16_t)~(1u << id);
    }
    pthread_mutex_unlock(&interposers_mutex);
    if (ret == 0) {
        sji_ff_record_t rec = { .kind = SJI_FF_STOP, .id = (int16_t)id };
        sji_ff_send(fd, &rec);
    }
    return ret;
}

/**
 * write() on an evdev pad handle, which takes whole events as evdev_write()
 * does: EV_FF plays or stops an uploaded effect (value is the repeat count, 0
 * stops) or sets the gain, each going to the backend as one record, and every
 * other event is accepted and dropped, as the kernel drops what a device does
 * not take.
 */
static ssize_t sji_ev_write(int fd, const void *buf, size_t count) {
    const size_t size = sizeof(struct input_event);
    if (count != 0 && count < size) {
        errno = EINVAL;
        return -1;
    }
    size_t n = count / size;
    for (size_t i = 0; i < n; i++) {
        struct input_event ev;
        memcpy(&ev, (const char *)buf + i * size, size);
        if (ev.type != EV_FF) continue;
        sji_ff_record_t rec;
        memset(&rec, 0, sizeof(rec));
        uint16_t value = (uint16_t)(ev.value < 0 ? 0 : (ev.value > 0xffff ? 0xffff : ev.value));
        if (ev.code == FF_GAIN) {
            rec.kind = SJI_FF_GAIN;
            rec.count = value;
        } else {
            struct ff_effect effect;
            int h = -1, known = 0;
            pthread_mutex_lock(&interposers_mutex);
            js_interposer_t *it = find_interposer_for_fd_locked(fd, NULL, &h);
            if (it != NULL && h >= 0 && ev.code < SJI_FF_EFFECTS &&
                (it->handles[h].ff_used & (1u << ev.code))) {
                effect = it->handles[h].ff[ev.code];
                known = 1;
            }
            pthread_mutex_unlock(&interposers_mutex);
            if (!known) continue;
            rec.id = (int16_t)ev.code;
            rec.kind = value > 0 ? SJI_FF_PLAY : SJI_FF_STOP;
            if (value > 0) {
                sji_ff_magnitudes(&effect, &rec.strong, &rec.weak);
                rec.length_ms = effect.replay.length;
                rec.delay_ms = effect.replay.delay;
                rec.count = value;
            }
        }
        sji_ff_send(fd, &rec);
    }
    return (ssize_t)(n * size);
}

/* Defined with the inotify shadow watches below, and made recursive with the other. */
static pthread_mutex_t inotify_mutex;

/* Constructor: logging, recursive table locks, socket directory, real libc
 * entry points. The locks are made recursive here rather than declared so, because only
 * glibc has a static initializer for it; nothing can be open before this runs, so every
 * hook is on its lock-free path until it does. The constructors of the application's own
 * libraries run before this one, so a hook they call resolves its real entry point itself. */
__attribute__((constructor)) void init_interposer() {
    sji_logging_init();

    pthread_mutexattr_t recursive;
    if (pthread_mutexattr_init(&recursive) == 0) {
        pthread_mutexattr_settype(&recursive, PTHREAD_MUTEX_RECURSIVE);
        pthread_mutex_init(&interposers_mutex, &recursive);
        pthread_mutex_init(&inotify_mutex, &recursive);
        pthread_mutexattr_destroy(&recursive);
    }

    /* The sockets are in SELKIES_JS_SOCKET_PATH, else XDG_RUNTIME_DIR, else this user's own
     * directory under /tmp, where the backend binds them. */
    const char *sock_dir = getenv("SELKIES_JS_SOCKET_PATH");
    if (!sock_dir || !sock_dir[0])
        sock_dir = getenv("XDG_RUNTIME_DIR");
    char fallback[32];
    if (!sock_dir || !sock_dir[0]) {
        snprintf(fallback, sizeof(fallback), SOCKET_DIR_FALLBACK, (unsigned)geteuid());
        sock_dir = fallback;
    }
    for (size_t i = 0; i < NUM_INTERPOSERS(); i++) {
        char newpath[sizeof(interposers[i].socket_path)];
        int n = snprintf(newpath, sizeof(newpath), "%s/%s", sock_dir, interposers[i].socket_path);
        if (n > 0 && (size_t)n < sizeof(newpath))
            memcpy(interposers[i].socket_path, newpath, (size_t)n + 1);
    }

    if (load_real_func(&real_open, "open") < 0) sji_log_error("CRITICAL: Failed to load real 'open'.");
    if (load_real_func(&real_ioctl, "ioctl") < 0) sji_log_error("CRITICAL: Failed to load real 'ioctl'.");
    if (load_real_func(&real_epoll_ctl, "epoll_ctl") < 0) sji_log_error("CRITICAL: Failed to load real 'epoll_ctl'.");
    if (load_real_func(&real_close, "close") < 0) sji_log_error("CRITICAL: Failed to load real 'close'.");
    if (load_real_func(&real_read, "read") < 0) sji_log_error("CRITICAL: Failed to load real 'read'.");
    if (load_real_func(&real_write, "write") < 0) sji_log_error("CRITICAL: Failed to load real 'write'.");
    if (load_real_func(&real_access, "access") < 0) sji_log_error("CRITICAL: Failed to load real 'access'.");
    if (load_real_func(&real_fstat, "fstat") < 0) sji_log_error("CRITICAL: Failed to load real 'fstat'.");
    if (load_real_func(&real_stat, "stat") < 0) sji_log_error("CRITICAL: Failed to load real 'stat'.");
    if (load_real_func(&real_lstat, "lstat") < 0) sji_log_error("CRITICAL: Failed to load real 'lstat'.");
    load_real_func(&real_open64, "open64");
    load_real_func(&real_openat, "openat");
    load_real_func(&real_openat64, "openat64");
#ifdef __GLIBC__
    load_real_func(&real___open_2, "__open_2");
    load_real_func(&real___open64_2, "__open64_2");
    load_real_func(&real___openat_2, "__openat_2");
    load_real_func(&real___openat64_2, "__openat64_2");
    load_real_func(&real___read_chk, "__read_chk");
#endif
    load_real_func(&real_opendir, "opendir");
    load_real_func(&real_readdir, "readdir");
    load_real_func(&real_closedir, "closedir");
    load_real_func(&real_scandir, "scandir");
#ifdef SJI_LFS64
    load_real_func(&real_readdir64, "readdir64");
    load_real_func(&real_scandir64, "scandir64");
#endif
    load_real_func(&real_inotify_add_watch, "inotify_add_watch");
    load_real_func(&real_inotify_rm_watch, "inotify_rm_watch");
    sji_log_info("Selkies Input Interposer initialized, sockets in %s. Logging is %s.", sock_dir,
                 g_sji_log_enabled ? "ENABLED" : "DISABLED");
}

static int make_socket_nonblocking(int sockfd) {
    int flags = fcntl(sockfd, F_GETFL, 0);
    if (flags == -1) {
        sji_log_error("make_socket_nonblocking: fcntl(F_GETFL) failed for fd %d: %s", sockfd, strerror(errno));
        return -1;
    }
    if (!(flags & O_NONBLOCK)) {
        if (fcntl(sockfd, F_SETFL, flags | O_NONBLOCK) == -1) {
            sji_log_error("make_socket_nonblocking: fcntl(F_SETFL, O_NONBLOCK) failed for fd %d: %s", sockfd, strerror(errno));
            return -1;
        }
        sji_log_info("Socket fd %d successfully set to O_NONBLOCK.", sockfd);
    } else {
        sji_log_debug("Socket fd %d was already O_NONBLOCK.", sockfd);
    }
    return 0;
}

/* Defined with the dynamic-uinput helpers below; access() and is_interposed_path
 * consult it to treat a live app-created node as one of ours. */
static int udyn_path_live(const char *path);
/* The node a consumer of an app-created device has open on `fd`, written to
 * `path`; zero when `fd` is not one. The fstat hooks forge it. */
static int udyn_consumer_node(int fd, char *path, size_t len);

/**
 * Interposed access(): the device paths are always accessible (the real call
 * is made only for the log); everything else passes through.
 */
int access(const char *pathname, int mode) {
    if (!real_access) {
        if (load_real_func(&real_access, "access") < 0 || !real_access) {
            fprintf(stderr, "[SJI][CRITICAL][access] Real 'access' function not loaded and couldn't be loaded on demand for path: %s\n", pathname ? pathname : "NULL_PATH");
            errno = EFAULT;
            return -1;
        }
    }

    int is_our_target_device = 0;
    if (pathname) {
        for (size_t i = 0; i < NUM_INTERPOSERS(); ++i) {
            if (strcmp(pathname, interposers[i].open_dev_name) == 0) {
                is_our_target_device = 1;
                break;
            }
        }
        if (!is_our_target_device && udyn_path_live(pathname)) {
            is_our_target_device = 1;
        }
    }

    if (is_our_target_device) {
        sji_log_info("Intercepted access for OUR DEVICE: '%s' (mode: 0x%x)", pathname, mode);

        int original_errno = errno;
        int real_return_value = real_access(pathname, mode);
        int real_errno_after_call = errno;
        
        sji_log_info("Real access for '%s' (mode 0x%x) would have returned %d (errno: %d - %s)",
                     pathname, mode, real_return_value, real_errno_after_call,
                     (real_errno_after_call != 0 ? strerror(real_errno_after_call) : "Success (errno 0)"));
        
        errno = original_errno;

        sji_log_info("Forcing SUCCESS (return 0) for access on '%s'", pathname);
        errno = 0;
        return 0;

    } else {
        return real_access(pathname, mode);
    }
}

/* The device index after `prefix`, or -1 when `path` is not that prefix followed
 * by digits alone. Parsed by hand because glibc 2.38 redirects sscanf to
 * __isoc23_sscanf, and referencing that symbol would stop this library from
 * loading on every distribution older than the one it was built on. */
static int dev_index_after(const char *path, const char *prefix) {
    size_t prefix_len = strlen(prefix);
    if (strncmp(path, prefix, prefix_len) != 0) return -1;
    const char *digits = path + prefix_len;
    if (*digits == '\0') return -1;
    int index = 0;
    for (const char *c = digits; *c != '\0'; c++) {
        if (*c < '0' || *c > '9') return -1;
        if (index > (INT_MAX - (*c - '0')) / 10) return -1;
        index = index * 10 + (*c - '0');
    }
    return index;
}

/* App-created uinput devices (see the block before common_open_logic): an
 * application under the preload that opens /dev/uinput and UI_DEV_CREATEs a
 * device is given a dynamic evdev node here, backed by a socket the creating
 * process serves and sibling processes read. The node numbers sit well above
 * the fixed pads (event1000-1003) and any real device. */
#define UINPUT_DEV_PATH "/dev/uinput"
#define UDYN_EVENT_BASE 3000
#define UDYN_MAX 16

/* The socket directory shared with the fixed pads and fake-udev, derived from
 * the first evdev slot's socket path so it follows SELKIES_JS_SOCKET_PATH. */
static void udyn_sock_dir(char *out, size_t n) {
    const char *path = interposers[NUM_JS_INTERPOSERS].socket_path;
    const char *slash = strrchr(path, '/');
    if (!slash) {
        snprintf(out, n, ".");
        return;
    }
    snprintf(out, n, "%.*s", slash == path ? 1 : (int)(slash - path), path);
}

/* Whether the socket directory can be bound in or watched: the /tmp fallback
 * is made mode 0700 where missing, as the backend makes it, and refused unless
 * it is a directory of this user's alone; a directory the environment names is
 * taken as it is. */
static int sock_dir_ready(const char *dir) {
    char fallback[32];
    snprintf(fallback, sizeof(fallback), SOCKET_DIR_FALLBACK, (unsigned)geteuid());
    if (strcmp(dir, fallback) != 0) return 1;
    struct stat st;
    if (mkdir(dir, 0700) != 0 && errno != EEXIST) return 0;
    return lstat(dir, &st) == 0 && S_ISDIR(st.st_mode) && st.st_uid == geteuid() &&
           (st.st_mode & 0777) == 0700;
}

static void udyn_sock_path(int num, char *out, size_t n) {
    char dir[256];
    udyn_sock_dir(dir, sizeof(dir));
    snprintf(out, n, "%s/selkies_event%d.sock", dir, num);
}

static void udyn_desc_path(int num, char *out, size_t n) {
    char dir[256];
    udyn_sock_dir(dir, sizeof(dir));
    snprintf(out, n, "%s/selkies_event%d.desc", dir, num);
}

/* The dynamic event index a path names, or -1 when it is not a dynamic node. */
static int udyn_index_for_path(const char *path) {
    if (!path) return -1;
    int num = dev_index_after(path, "/dev/input/event");
    return (num >= UDYN_EVENT_BASE && num < UDYN_EVENT_BASE + UDYN_MAX) ? num : -1;
}

/* Whether dynamic node `num` has a bound server socket, so it is advertised and
 * opened only while a creator is serving it. */
static int udyn_node_live(int num) {
    if (!real_access) return 0;
    char sock[PATH_MAX];
    udyn_sock_path(num, sock, sizeof(sock));
    int saved = errno;
    int live = real_access(sock, F_OK) == 0;
    errno = saved;
    return live;
}

/* Whether the session's own user, or root, runs `fd`'s peer or owns the file
 * it is open on. The socket directory can be shared with other accounts, and
 * whoever held a name in it would otherwise serve this application a device
 * and every event it reads. */
static int peer_is_session_user(int fd) {
    struct ucred cred;
    socklen_t len = sizeof(cred);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) != 0) return 0;
    return cred.uid == geteuid() || cred.uid == 0;
}

static int file_is_session_users(int fd) {
    struct stat st;
    return fstat(fd, &st) == 0 && (st.st_uid == geteuid() || st.st_uid == 0);
}

/* Whether a creator is accepting on dynamic node `num`. A socket file left by a
 * creator that died without unlinking it refuses the connection, so its number
 * can be reclaimed. */
static int udyn_node_accepting(int num) {
    char sock[PATH_MAX];
    udyn_sock_path(num, sock, sizeof(sock));
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return 1;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, sock, sizeof(addr.sun_path) - 1);
    int saved = errno;
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    int refused = rc < 0 && (errno == ECONNREFUSED || errno == ENOENT);
    if (real_close) real_close(fd); else close(fd);
    errno = saved;
    return !refused;
}

static int udyn_path_live(const char *path) {
    int num = udyn_index_for_path(path);
    return num >= 0 && udyn_node_live(num);
}

/* Forged character device: SDL dedupes devices by st_rdev, and a socket would
 * report 0 or a generic id, so each node gets input major 13 with its own index
 * as minor, an event node's from evdev's first as the kernel numbers them and
 * fake-udev reports. Field names are identical in struct stat and stat64, so one macro
 * fills either. */
#define FILL_FAKE_STAT_FIELDS(buf, path) do {                              \
    (buf)->st_mode = S_IFCHR | 0666;                                       \
    int _dev_num = dev_index_after((path), "/dev/input/event");            \
    if (_dev_num >= 0) _dev_num += 64; /* evdev's first minor */           \
    if (_dev_num < 0) _dev_num = dev_index_after((path), "/dev/input/js"); \
    (buf)->st_rdev = makedev(13, _dev_num < 0 ? 9999 : _dev_num);          \
    (buf)->st_uid = 0;                                                     \
    (buf)->st_gid = 0;                                                     \
    (buf)->st_size = 0;                                                    \
    (buf)->st_blksize = 4096;                                              \
    (buf)->st_blocks = 0;                                                  \
    (buf)->st_nlink = 1;                                                   \
} while (0)

static void fill_fake_stat(const char* path, struct stat *buf) {
    FILL_FAKE_STAT_FIELDS(buf, path);
}

#ifdef SJI_LFS64
static void fill_fake_stat64(const char* path, struct stat64 *buf) {
    FILL_FAKE_STAT_FIELDS(buf, path);
}
#endif

/* Whether `pathname` is a node this library forges: a pad's, or a live dynamic
 * device's. */
static int is_interposed_path(const char *pathname) {
    if (!pathname) return 0;
    for (size_t i = 0; i < NUM_INTERPOSERS(); i++) {
        if (strcmp(pathname, interposers[i].open_dev_name) == 0) return 1;
    }
    return udyn_path_live(pathname);
}

int fstat(int fd, struct stat *buf) {
    if (!real_fstat) {
         if (load_real_func(&real_fstat, "fstat") < 0) {
             errno = EFAULT;
             return -1;
         }
    }

    char dyn[32];
    if (udyn_consumer_node(fd, dyn, sizeof(dyn))) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(dyn, buf);
        return 0;
    }
    if (no_interposed_handles()) {
        return real_fstat(fd, buf);
    }
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *interposer = find_interposer_for_fd_locked(fd, NULL, NULL);
    if (interposer != NULL) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(interposer->open_dev_name, buf);
        /* Log after unlock so a blocked stderr can't stall other hooked calls. */
        const char *dev = interposer->open_dev_name;
        pthread_mutex_unlock(&interposers_mutex);
        sji_log_debug("Intercepted fstat for fd %d (%s), returning fake rdev %d:%d",
            fd, dev, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    pthread_mutex_unlock(&interposers_mutex);
    return real_fstat(fd, buf);
}

int stat(const char *pathname, struct stat *buf) {
    if (!real_stat) {
        if (load_real_func(&real_stat, "stat") < 0) {
            errno = EFAULT;
            return -1;
        }
    }

    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(pathname, buf);
        sji_log_debug("Intercepted stat for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real_stat(pathname, buf);
}

int lstat(const char *pathname, struct stat *buf) {
    if (!real_lstat) {
        if (load_real_func(&real_lstat, "lstat") < 0) {
            errno = EFAULT;
            return -1;
        }
    }

    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(pathname, buf);
        sji_log_debug("Intercepted lstat for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real_lstat(pathname, buf);
}

#ifdef SJI_LFS64
int stat64(const char *pathname, struct stat64 *buf) {
    if (!real_stat64) {
        if (load_real_func(&real_stat64, "stat64") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(pathname, buf);
        sji_log_debug("Intercepted stat64 for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real_stat64(pathname, buf);
}

int lstat64(const char *pathname, struct stat64 *buf) {
    if (!real_lstat64) {
        if (load_real_func(&real_lstat64, "lstat64") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(pathname, buf);
        sji_log_debug("Intercepted lstat64 for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real_lstat64(pathname, buf);
}

int fstat64(int fd, struct stat64 *buf) {
    if (!real_fstat64) {
        if (load_real_func(&real_fstat64, "fstat64") < 0) { errno = EFAULT; return -1; }
    }
    char dyn[32];
    if (udyn_consumer_node(fd, dyn, sizeof(dyn))) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(dyn, buf);
        return 0;
    }
    if (no_interposed_handles()) {
        return real_fstat64(fd, buf);
    }
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *interposer = find_interposer_for_fd_locked(fd, NULL, NULL);
    if (interposer != NULL) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(interposer->open_dev_name, buf);
        const char *dev = interposer->open_dev_name;
        pthread_mutex_unlock(&interposers_mutex);
        sji_log_debug("Intercepted fstat64 for fd %d (%s), returning fake rdev %d:%d",
            fd, dev, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    pthread_mutex_unlock(&interposers_mutex);
    return real_fstat64(fd, buf);
}
#endif /* SJI_LFS64 */

#ifdef __GLIBC__
/* `ver` is the caller's struct-stat ABI version: irrelevant for the forged
 * nodes, forwarded verbatim otherwise. Same for the five variants below. */
int __xstat(int ver, const char *pathname, struct stat *buf) {
    if (!real___xstat) {
        if (load_real_func(&real___xstat, "__xstat") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(pathname, buf);
        sji_log_debug("Intercepted __xstat for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real___xstat(ver, pathname, buf);
}

int __lxstat(int ver, const char *pathname, struct stat *buf) {
    if (!real___lxstat) {
        if (load_real_func(&real___lxstat, "__lxstat") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(pathname, buf);
        sji_log_debug("Intercepted __lxstat for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real___lxstat(ver, pathname, buf);
}

int __fxstat(int ver, int fd, struct stat *buf) {
    if (!real___fxstat) {
        if (load_real_func(&real___fxstat, "__fxstat") < 0) { errno = EFAULT; return -1; }
    }
    char dyn[32];
    if (udyn_consumer_node(fd, dyn, sizeof(dyn))) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(dyn, buf);
        return 0;
    }
    if (no_interposed_handles()) {
        return real___fxstat(ver, fd, buf);
    }
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *interposer = find_interposer_for_fd_locked(fd, NULL, NULL);
    if (interposer != NULL) {
        memset(buf, 0, sizeof(struct stat));
        fill_fake_stat(interposer->open_dev_name, buf);
        const char *dev = interposer->open_dev_name;
        pthread_mutex_unlock(&interposers_mutex);
        sji_log_debug("Intercepted __fxstat for fd %d (%s), returning fake rdev %d:%d",
            fd, dev, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    pthread_mutex_unlock(&interposers_mutex);
    return real___fxstat(ver, fd, buf);
}

int __xstat64(int ver, const char *pathname, struct stat64 *buf) {
    if (!real___xstat64) {
        if (load_real_func(&real___xstat64, "__xstat64") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(pathname, buf);
        sji_log_debug("Intercepted __xstat64 for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real___xstat64(ver, pathname, buf);
}

int __lxstat64(int ver, const char *pathname, struct stat64 *buf) {
    if (!real___lxstat64) {
        if (load_real_func(&real___lxstat64, "__lxstat64") < 0) { errno = EFAULT; return -1; }
    }
    if (is_interposed_path(pathname)) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(pathname, buf);
        sji_log_debug("Intercepted __lxstat64 for %s, returning fake rdev %d:%d",
            pathname, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    return real___lxstat64(ver, pathname, buf);
}

int __fxstat64(int ver, int fd, struct stat64 *buf) {
    if (!real___fxstat64) {
        if (load_real_func(&real___fxstat64, "__fxstat64") < 0) { errno = EFAULT; return -1; }
    }
    char dyn[32];
    if (udyn_consumer_node(fd, dyn, sizeof(dyn))) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(dyn, buf);
        return 0;
    }
    if (no_interposed_handles()) {
        return real___fxstat64(ver, fd, buf);
    }
    pthread_mutex_lock(&interposers_mutex);
    js_interposer_t *interposer = find_interposer_for_fd_locked(fd, NULL, NULL);
    if (interposer != NULL) {
        memset(buf, 0, sizeof(struct stat64));
        fill_fake_stat64(interposer->open_dev_name, buf);
        const char *dev = interposer->open_dev_name;
        pthread_mutex_unlock(&interposers_mutex);
        sji_log_debug("Intercepted __fxstat64 for fd %d (%s), returning fake rdev %d:%d",
            fd, dev, major(buf->st_rdev), minor(buf->st_rdev));
        return 0;
    }
    pthread_mutex_unlock(&interposers_mutex);
    return real___fxstat64(ver, fd, buf);
}
#endif /* __GLIBC__ */

#define SJI_INPUT_DIR "/dev/input"

/* "SJI": a non-zero d_ino base that cannot collide with real /dev/input inodes. */
#define SJI_SYNTH_INO_BASE 0x00534A49u

/* True when `path` names /dev/input (trailing slashes tolerated), the only
 * directory whose listing is augmented. */
static int is_dev_input_dir(const char *path) {
    if (!path) return 0;
    size_t len = strlen(path);
    while (len > 1 && path[len - 1] == '/') len--;
    return len == strlen(SJI_INPUT_DIR) && strncmp(path, SJI_INPUT_DIR, len) == 0;
}

/* The evdev slot (0..NUM_EV_INTERPOSERS-1) whose node basename is `name`, or -1;
 * dedupes a synthetic entry against a real one of the same name. */
static int ev_slot_for_basename(const char *name) {
    if (!name) return -1;
    for (int i = 0; i < NUM_EV_INTERPOSERS; i++) {
        const char *dev = interposers[NUM_JS_INTERPOSERS + i].open_dev_name;
        const char *slash = strrchr(dev, '/');
        if (strcmp(name, slash ? slash + 1 : dev) == 0) return i;
    }
    return -1;
}

/* Whether evdev slot `i` has a bound server socket. Only bound slots are
 * advertised, so a scanner never opens a node the server is not serving (which
 * would cost the full connect timeout before failing). */
static int ev_slot_socket_live(int i) {
    if (!real_access) return 0;
    /* errno must survive: the readdir/scandir caller reads it to tell
     * end-of-directory from an error. */
    int saved = errno;
    int live = real_access(interposers[NUM_JS_INTERPOSERS + i].socket_path, F_OK) == 0;
    errno = saved;
    return live;
}

static const char *ev_slot_basename(int i) {
    const char *dev = interposers[NUM_JS_INTERPOSERS + i].open_dev_name;
    const char *slash = strrchr(dev, '/');
    return slash ? slash + 1 : dev;
}

/* Synthetic /dev/input entries: the fixed evdev slots (0..NUM_EV_INTERPOSERS-1)
 * followed by the app-created uinput nodes (event3000 + n). A sandbox that
 * hides udev (pressure-vessel) leaves SDL scanning this directory, so a device
 * a sibling process created, such as a Steam Input virtual gamepad, has to be
 * listed here to be found at all. */
#define SJI_SYNTH_COUNT (NUM_EV_INTERPOSERS + UDYN_MAX)
_Static_assert(SJI_SYNTH_COUNT <= 32, "synthetic entries are tracked in 32-bit masks");

/* A dynamic node counts once both its socket and its descriptor exist: the
 * creator binds before it writes the descriptor, and a consumer cannot open the
 * node without it. */
static int synth_live(int s) {
    if (s < NUM_EV_INTERPOSERS) return ev_slot_socket_live(s);
    int num = UDYN_EVENT_BASE + (s - NUM_EV_INTERPOSERS);
    if (!udyn_node_live(num)) return 0;
    char desc[PATH_MAX];
    udyn_desc_path(num, desc, sizeof(desc));
    int saved = errno;
    int ok = real_access && real_access(desc, F_OK) == 0;
    errno = saved;
    return ok;
}

static void synth_basename(int s, char *out, size_t n) {
    if (s < NUM_EV_INTERPOSERS) {
        snprintf(out, n, "%s", ev_slot_basename(s));
        return;
    }
    snprintf(out, n, "event%d", UDYN_EVENT_BASE + (s - NUM_EV_INTERPOSERS));
}

/* The synthetic entry whose basename is `name`, or -1. */
static int synth_for_basename(const char *name) {
    int slot = ev_slot_for_basename(name);
    if (slot >= 0 || !name) return slot;
    if (strncmp(name, "event", 5) != 0) return -1;
    char *end = NULL;
    long num = strtol(name + 5, &end, 10);
    if (end == name + 5 || *end != '\0') return -1;
    /* The dynamic slot whose node this is, matched rather than computed from `num`. */
    for (int i = 0; i < UDYN_MAX; i++) {
        if (num == UDYN_EVENT_BASE + i) return NUM_EV_INTERPOSERS + i;
    }
    return -1;
}

/* Per-open() state for a /dev/input DIR* stream: which synthetic slots the
 * real listing already carried (never emit those twice), which this stream has
 * already emitted, the next slot to consider, and the buffers the emitted
 * dirent points into (owned by the stream, valid until the next readdir). */
typedef struct {
    DIR *dir;
    uint32_t seen_mask;
    uint32_t emitted_mask;
    int cursor;
    struct dirent buf;
#ifdef SJI_LFS64
    struct dirent64 buf64;
#endif
} sji_dir_stream_t;

#define SJI_MAX_DIR_STREAMS 32
static sji_dir_stream_t dir_streams[SJI_MAX_DIR_STREAMS];
static pthread_mutex_t dir_streams_mutex = PTHREAD_MUTEX_INITIALIZER;

/* Must hold dir_streams_mutex. */
static sji_dir_stream_t *find_dir_stream_locked(DIR *dir) {
    for (int i = 0; i < SJI_MAX_DIR_STREAMS; i++) {
        if (dir_streams[i].dir == dir) return &dir_streams[i];
    }
    return NULL;
}

/* The next unseen, unemitted, live synthetic entry for this stream, or -1 when
 * the synthetic entries are exhausted. Marks the entry emitted. Holds the mutex. */
static int next_synth_slot_locked(sji_dir_stream_t *st) {
    for (; st->cursor < SJI_SYNTH_COUNT; st->cursor++) {
        int slot = st->cursor;
        if (st->seen_mask & (1u << slot)) continue;
        if (st->emitted_mask & (1u << slot)) continue;
        if (!synth_live(slot)) continue;
        st->emitted_mask |= (1u << slot);
        st->cursor++;
        return slot;
    }
    return -1;
}

/* Tags a /dev/input stream so its readdir augments the listing; a stream that
 * cannot be tagged (table full, other directory) behaves like the real one. */
DIR *opendir(const char *name) {
    if (load_real_func(&real_opendir, "opendir") < 0) {
        errno = EFAULT;
        return NULL;
    }
    DIR *dir = real_opendir(name);
    if (dir && is_dev_input_dir(name)) {
        pthread_mutex_lock(&dir_streams_mutex);
        sji_dir_stream_t *slot = find_dir_stream_locked(NULL);
        if (slot) {
            memset(slot, 0, sizeof(*slot));
            slot->dir = dir;
        }
        pthread_mutex_unlock(&dir_streams_mutex);
        sji_log_debug("Intercepted opendir(%s); augmenting listing.", name);
    }
    return dir;
}

/* Releases the tag before the DIR* is freed, so a later opendir reusing the
 * pointer starts clean. */
int closedir(DIR *dirp) {
    if (load_real_func(&real_closedir, "closedir") < 0) {
        errno = EFAULT;
        return -1;
    }
    pthread_mutex_lock(&dir_streams_mutex);
    sji_dir_stream_t *st = find_dir_stream_locked(dirp);
    if (st) st->dir = NULL;
    pthread_mutex_unlock(&dir_streams_mutex);
    return real_closedir(dirp);
}

/* Real entries first (noting any that match an interposer node so it is not
 * duplicated), then one synthetic evdev entry per call until the bound slots
 * are exhausted, then NULL. readdir64 below is the same for dirent64. */
struct dirent *readdir(DIR *dirp) {
    if (load_real_func(&real_readdir, "readdir") < 0) {
        errno = EFAULT;
        return NULL;
    }
    pthread_mutex_lock(&dir_streams_mutex);
    int tagged = find_dir_stream_locked(dirp) != NULL;
    pthread_mutex_unlock(&dir_streams_mutex);
    if (!tagged) return real_readdir(dirp);

    int saved_errno = errno;
    struct dirent *ent = real_readdir(dirp);
    if (ent) {
        int slot = synth_for_basename(ent->d_name);
        if (slot >= 0) {
            pthread_mutex_lock(&dir_streams_mutex);
            sji_dir_stream_t *st = find_dir_stream_locked(dirp);
            if (st) st->seen_mask |= (1u << slot);
            pthread_mutex_unlock(&dir_streams_mutex);
        }
        return ent;
    }

    pthread_mutex_lock(&dir_streams_mutex);
    sji_dir_stream_t *st = find_dir_stream_locked(dirp);
    struct dirent *out = NULL;
    if (st) {
        int slot = next_synth_slot_locked(st);
        if (slot >= 0) {
            memset(&st->buf, 0, sizeof(st->buf));
            st->buf.d_ino = SJI_SYNTH_INO_BASE + slot;
            st->buf.d_type = DT_CHR;
            st->buf.d_reclen = sizeof(st->buf);
            synth_basename(slot, st->buf.d_name, sizeof(st->buf.d_name));
            out = &st->buf;
        }
    }
    pthread_mutex_unlock(&dir_streams_mutex);
    /* The caller reads errno to tell EOF from error; hand back what it was. */
    errno = saved_errno;
    return out;
}

/* Appends the live synthetic nodes not already present and passing `passes` to a
 * scandir result (allocated like scandir's own entries, so the caller frees
 * them), then re-sorts with `compare`. Shared by the 32- and 64-bit variants
 * through the element size and dirent writer. */
static int augment_scandir(void ***namelist, int n, size_t entry_size,
                           int (*passes)(const void *),
                           int (*compare)(const void *, const void *),
                           void (*fill)(void *ent, int slot)) {
    if (n < 0) return n;
    uint32_t seen = 0;
    for (int i = 0; i < n; i++) {
        /* d_name sits at the same offset in dirent and dirent64. */
        int slot = synth_for_basename(((struct dirent *)(*namelist)[i])->d_name);
        if (slot >= 0) seen |= (1u << slot);
    }
    for (int slot = 0; slot < SJI_SYNTH_COUNT; slot++) {
        if (seen & (1u << slot)) continue;
        if (!synth_live(slot)) continue;
        void *ent = malloc(entry_size);
        if (!ent) break;
        fill(ent, slot);
        if (passes && !passes(ent)) {
            free(ent);
            continue;
        }
        void **grown = realloc(*namelist, (size_t)(n + 1) * sizeof(void *));
        if (!grown) {
            free(ent);
            break;
        }
        *namelist = grown;
        grown[n++] = ent;
    }
    if (compare && n > 1) qsort(*namelist, (size_t)n, sizeof(void *), compare);
    return n;
}

static void fill_scandir_dirent(void *ent, int slot) {
    struct dirent *d = ent;
    memset(d, 0, sizeof(*d));
    d->d_ino = SJI_SYNTH_INO_BASE + slot;
    d->d_type = DT_CHR;
    d->d_reclen = sizeof(*d);
    synth_basename(slot, d->d_name, sizeof(d->d_name));
}

/* scandir hands the comparator (const struct dirent **); qsort calls it with
 * the addresses of the array elements, which are exactly those pointers. */
struct sji_scandir_ctx {
    int (*filter)(const struct dirent *);
    int (*compar)(const struct dirent **, const struct dirent **);
};
static __thread struct sji_scandir_ctx sji_scandir_ctx;
static int sji_scandir_passes(const void *ent) {
    return sji_scandir_ctx.filter(ent);
}
static int sji_scandir_compare(const void *a, const void *b) {
    return sji_scandir_ctx.compar((const struct dirent **)a, (const struct dirent **)b);
}

int scandir(const char *dirp, struct dirent ***namelist,
            int (*filter)(const struct dirent *),
            int (*compar)(const struct dirent **, const struct dirent **)) {
    if (load_real_func(&real_scandir, "scandir") < 0) {
        errno = EFAULT;
        return -1;
    }
    int n = real_scandir(dirp, namelist, filter, compar);
    if (n < 0 || !is_dev_input_dir(dirp)) return n;
    sji_scandir_ctx.filter = filter;
    sji_scandir_ctx.compar = compar;
    return augment_scandir((void ***)namelist, n, sizeof(struct dirent),
                           filter ? sji_scandir_passes : NULL,
                           compar ? sji_scandir_compare : NULL,
                           fill_scandir_dirent);
}

#ifdef SJI_LFS64
struct dirent64 *readdir64(DIR *dirp) {
    if (load_real_func(&real_readdir64, "readdir64") < 0) {
        errno = EFAULT;
        return NULL;
    }
    pthread_mutex_lock(&dir_streams_mutex);
    int tagged = find_dir_stream_locked(dirp) != NULL;
    pthread_mutex_unlock(&dir_streams_mutex);
    if (!tagged) return real_readdir64(dirp);

    int saved_errno = errno;
    struct dirent64 *ent = real_readdir64(dirp);
    if (ent) {
        int slot = synth_for_basename(ent->d_name);
        if (slot >= 0) {
            pthread_mutex_lock(&dir_streams_mutex);
            sji_dir_stream_t *st = find_dir_stream_locked(dirp);
            if (st) st->seen_mask |= (1u << slot);
            pthread_mutex_unlock(&dir_streams_mutex);
        }
        return ent;
    }

    pthread_mutex_lock(&dir_streams_mutex);
    sji_dir_stream_t *st = find_dir_stream_locked(dirp);
    struct dirent64 *out = NULL;
    if (st) {
        int slot = next_synth_slot_locked(st);
        if (slot >= 0) {
            memset(&st->buf64, 0, sizeof(st->buf64));
            st->buf64.d_ino = SJI_SYNTH_INO_BASE + slot;
            st->buf64.d_type = DT_CHR;
            st->buf64.d_reclen = sizeof(st->buf64);
            synth_basename(slot, st->buf64.d_name, sizeof(st->buf64.d_name));
            out = &st->buf64;
        }
    }
    pthread_mutex_unlock(&dir_streams_mutex);
    errno = saved_errno;
    return out;
}

static void fill_scandir_dirent64(void *ent, int slot) {
    struct dirent64 *d = ent;
    memset(d, 0, sizeof(*d));
    d->d_ino = SJI_SYNTH_INO_BASE + slot;
    d->d_type = DT_CHR;
    d->d_reclen = sizeof(*d);
    synth_basename(slot, d->d_name, sizeof(d->d_name));
}

struct sji_scandir64_ctx {
    int (*filter)(const struct dirent64 *);
    int (*compar)(const struct dirent64 **, const struct dirent64 **);
};
static __thread struct sji_scandir64_ctx sji_scandir64_ctx;
static int sji_scandir64_passes(const void *ent) {
    return sji_scandir64_ctx.filter(ent);
}
static int sji_scandir64_compare(const void *a, const void *b) {
    return sji_scandir64_ctx.compar((const struct dirent64 **)a, (const struct dirent64 **)b);
}

int scandir64(const char *dirp, struct dirent64 ***namelist,
              int (*filter)(const struct dirent64 *),
              int (*compar)(const struct dirent64 **, const struct dirent64 **)) {
    if (load_real_func(&real_scandir64, "scandir64") < 0) {
        errno = EFAULT;
        return -1;
    }
    int n = real_scandir64(dirp, namelist, filter, compar);
    if (n < 0 || !is_dev_input_dir(dirp)) return n;
    sji_scandir64_ctx.filter = filter;
    sji_scandir64_ctx.compar = compar;
    return augment_scandir((void ***)namelist, n, sizeof(struct dirent64),
                           filter ? sji_scandir64_passes : NULL,
                           compar ? sji_scandir64_compare : NULL,
                           fill_scandir_dirent64);
}
#endif /* SJI_LFS64 */

/**
 * Reads one js_config_t from a freshly connected socket. The socket is made
 * blocking for the read (and restored), while SO_RCVTIMEO makes real_read
 * return EAGAIN periodically so a monotonic deadline of
 * SOCKET_CONFIG_READ_TIMEOUT_MS caps the cumulative wait; a connected-but-silent
 * peer therefore cannot hang the opening thread. The peer-supplied button and
 * axis counts are clamped to the map array bounds.
 *
 * @return 0 with the config filled, -1 on read error, EOF, or timeout.
 */
static int read_socket_config(int sockfd, js_config_t *config_dest) {
    ssize_t bytes_to_read = sizeof(js_config_t);
    ssize_t bytes_read_total = 0;
    char *buffer_ptr = (char *)config_dest;
    int original_socket_flags = fcntl(sockfd, F_GETFL, 0);
    int socket_was_nonblocking = 0;

    struct timeval rcv_timeout = { .tv_sec = 1, .tv_usec = 0 };
    struct timeval saved_rcv_timeout;
    socklen_t saved_rcv_timeout_len = sizeof(saved_rcv_timeout);
    int have_saved_rcv_timeout =
        (getsockopt(sockfd, SOL_SOCKET, SO_RCVTIMEO, &saved_rcv_timeout, &saved_rcv_timeout_len) == 0);
    if (setsockopt(sockfd, SOL_SOCKET, SO_RCVTIMEO, &rcv_timeout, sizeof(rcv_timeout)) == -1) {
        sji_log_warn("read_socket_config: setsockopt(SO_RCVTIMEO) failed for sockfd %d: %s.", sockfd, strerror(errno));
    }
    struct timespec config_read_start;
    clock_gettime(CLOCK_MONOTONIC, &config_read_start);

    if (original_socket_flags == -1) {
        sji_log_warn("read_socket_config: fcntl(F_GETFL) failed for sockfd %d: %s. Cannot ensure blocking for config read.", sockfd, strerror(errno));
    } else if (original_socket_flags & O_NONBLOCK) {
        socket_was_nonblocking = 1;
        sji_log_debug("read_socket_config: sockfd %d is O_NONBLOCK. Temporarily setting to blocking for config read.", sockfd);
        if (fcntl(sockfd, F_SETFL, original_socket_flags & ~O_NONBLOCK) == -1) {
            sji_log_warn("read_socket_config: Failed to make sockfd %d blocking for config read: %s. Proceeding with potentially non-blocking read.", sockfd, strerror(errno));
        }
    }

    sji_log_info("Attempting to read joystick config (%zd bytes) from sockfd %d.", bytes_to_read, sockfd);
    while (bytes_read_total < bytes_to_read) {
        ssize_t current_read = real_read(sockfd, buffer_ptr + bytes_read_total, bytes_to_read - bytes_read_total);
        if (current_read == -1) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                struct timespec config_read_now;
                clock_gettime(CLOCK_MONOTONIC, &config_read_now);
                long elapsed_ms = (config_read_now.tv_sec - config_read_start.tv_sec) * 1000L +
                                  (config_read_now.tv_nsec - config_read_start.tv_nsec) / 1000000L;
                if (elapsed_ms >= SOCKET_CONFIG_READ_TIMEOUT_MS) {
                    sji_log_error("read_socket_config: timed out after %ldms waiting for config on sockfd %d (got %zd/%zd bytes).",
                                  elapsed_ms, sockfd, bytes_read_total, bytes_to_read);
                    goto config_read_cleanup;
                }
                sji_log_warn("read_socket_config: real_read on sockfd %d returned EAGAIN/EWOULDBLOCK. Retrying (elapsed %ldms).", sockfd, elapsed_ms);
                usleep(100000);
                continue;
            }
            sji_log_error("read_socket_config: real_read failed on sockfd %d: %s", sockfd, strerror(errno));
            goto config_read_cleanup;
        } else if (current_read == 0) {
            sji_log_error("read_socket_config: EOF on sockfd %d after %zd bytes (expected %zd). Peer closed connection?", sockfd, bytes_read_total, bytes_to_read);
            goto config_read_cleanup;
        }
        bytes_read_total += current_read;
    }

    /* Terminate the peer-supplied name before the %s log below reads past it. */
    if (strnlen(config_dest->name, CONTROLLER_NAME_MAX_LEN) == CONTROLLER_NAME_MAX_LEN) {
        config_dest->name[CONTROLLER_NAME_MAX_LEN-1] = '\0';
        sji_log_warn("Config name from server was not null-terminated within max length; forced termination.");
    }

    sji_log_info("Successfully read joystick config from sockfd %d: Name='%s', Vnd=0x%04x, Prd=0x%04x, Ver=0x%04x, Btns=%u, Axes=%u",
                 sockfd, config_dest->name, config_dest->vendor, config_dest->product, config_dest->version,
                 config_dest->num_btns, config_dest->num_axes);

    /* Unclamped peer counts would drive out-of-bounds reads of btn_map/axes_map
     * in the EVIOCGBIT handlers. */
    if (config_dest->num_btns > INTERPOSER_MAX_BTNS) {
        sji_log_warn("read_socket_config: num_btns %u exceeds max %u; clamping.", config_dest->num_btns, INTERPOSER_MAX_BTNS);
        config_dest->num_btns = INTERPOSER_MAX_BTNS;
    }
    if (config_dest->num_axes > INTERPOSER_MAX_AXES) {
        sji_log_warn("read_socket_config: num_axes %u exceeds max %u; clamping.", config_dest->num_axes, INTERPOSER_MAX_AXES);
        config_dest->num_axes = INTERPOSER_MAX_AXES;
    }

config_read_cleanup:
    if (have_saved_rcv_timeout) {
        setsockopt(sockfd, SOL_SOCKET, SO_RCVTIMEO, &saved_rcv_timeout, sizeof(saved_rcv_timeout));
    }
    if (socket_was_nonblocking && original_socket_flags != -1) {
        sji_log_debug("read_socket_config: Restoring O_NONBLOCK to sockfd %d.", sockfd);
        if (fcntl(sockfd, F_SETFL, original_socket_flags) == -1) {
            sji_log_warn("read_socket_config: Failed to restore O_NONBLOCK to sockfd %d: %s", sockfd, strerror(errno));
        }
    }
    return (bytes_read_total == bytes_to_read) ? 0 : -1;
}

/**
 * Connects to a device socket (retrying ENOENT/ECONNREFUSED for up to
 * SOCKET_CONNECT_TIMEOUT_MS), reads the device configuration, and sends the
 * one-byte architecture specifier. Works on locals and out-params only, never
 * the shared slot, so it runs without interposers_mutex; the caller publishes
 * the fd and config under the lock.
 *
 * @return The connected socket fd, or -1.
 */
static int connect_interposer_socket(const char *socket_path, js_config_t *config_dest) {
    int sockfd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (sockfd == -1) {
        sji_log_error("Failed to create socket for %s: %s", socket_path, strerror(errno));
        return -1;
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(struct sockaddr_un));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, socket_path, sizeof(addr.sun_path) - 1);

    int attempt = 0;
    long total_slept_us = 0;
    long timeout_us = SOCKET_CONNECT_TIMEOUT_MS * 1000;
    long sleep_interval_us = 10000;

    sji_log_info("Attempting to connect to %s (fd %d)...", socket_path, sockfd);
    while (connect(sockfd, (struct sockaddr *)&addr, sizeof(struct sockaddr_un)) == -1) {
        if (errno == ENOENT || errno == ECONNREFUSED) {
            if (total_slept_us >= timeout_us) {
                sji_log_error("Timed out connecting to socket %s after %dms.", socket_path, SOCKET_CONNECT_TIMEOUT_MS);
                goto connect_fail;
            }
            if (attempt == 0 || (attempt % 10 == 0)) {
                 sji_log_warn("Connection to %s refused/not found, retrying (attempt %d, elapsed %ldms)...",
                              socket_path, attempt + 1, total_slept_us / 1000);
            }
            usleep(sleep_interval_us);
            total_slept_us += sleep_interval_us;
            attempt++;
            continue;
        }
        sji_log_error("Failed to connect to socket %s: %s", socket_path, strerror(errno));
        goto connect_fail;
    }
    if (!peer_is_session_user(sockfd)) {
        sji_log_error("Refusing socket %s: another user serves it.", socket_path);
        goto connect_fail;
    }
    sji_log_info("Connected to socket %s (fd %d).", socket_path, sockfd);

    if (read_socket_config(sockfd, config_dest) != 0) {
        sji_log_error("Failed to read config from socket %s.", socket_path);
        goto connect_fail;
    }

    unsigned char arch_byte[1] = { (unsigned char)sizeof(long) };
    sji_log_info("Sending architecture specifier (%u bytes, value: %u) to %s.", (unsigned int)sizeof(arch_byte), arch_byte[0], socket_path);
    if (real_write(sockfd, arch_byte, sizeof(arch_byte)) != sizeof(arch_byte)) {
        sji_log_error("Failed to send architecture specifier to %s: %s", socket_path, strerror(errno));
        goto connect_fail;
    }
    return sockfd;

connect_fail:
    real_close(sockfd);
    return -1;
}

/* ==== App-created uinput devices ======================================= */
/* An application under the preload with no writable kernel /dev/uinput (an
 * unprivileged container) still creates virtual input devices here: its
 * open("/dev/uinput"), the UI_* setup ioctls, and the event writes are served
 * in userspace. UI_DEV_CREATE binds a socket in the shared directory and
 * writes a descriptor file beside it; the events the creator writes fan out to
 * every sibling process that opens the resulting /dev/input/eventN, whose
 * EVIOCG* answers and udev identity come from that descriptor. On a host with a
 * writable /dev/uinput this path is never taken -- the kernel node opens for
 * real and the app's device is a true kernel device. */

#define UDYN_DESC_MAGIC 0x4a444e55u
#define UDYN_DESC_VERSION 3u
#define UDYN_UNIQ_LEN 32
#define UDYN_BYTES(max) (((max) / 8) + 1)
#define UDYN_MAX_CLIENTS 16

/* Device identity and capability set, shared across processes as
 * selkies_event<N>.desc so a consumer and fake-udev answer without the creator.
 * Every field is fixed-width, so the layout is the same for 32- and 64-bit
 * processes. event_size (version 2) is the creator's struct input_event size,
 * which differs between i386 (16 bytes) and x86_64 (24 bytes): a 32-bit Steam
 * client creates the virtual gamepads a 64-bit game reads, and the kernel's
 * compat layer that would translate between them is not in this path. A
 * version 1 descriptor ends before it and is read as the reader's own size.
 * uniq (version 3) is the EVIOCGUNIQ answer, which pairs a node with the
 * device it belongs to (a pad's motion sensors with the pad, as SDL pairs
 * them); empty, and before version 3, it is SUIN<N>. */
typedef struct {
    uint32_t magic;
    uint32_t version;
    uint16_t bustype;
    uint16_t vendor;
    uint16_t product;
    uint16_t version_id;
    char name[UINPUT_MAX_NAME_SIZE];
    uint8_t evbits[UDYN_BYTES(EV_MAX)];
    uint8_t keybits[UDYN_BYTES(KEY_MAX)];
    uint8_t relbits[UDYN_BYTES(REL_MAX)];
    uint8_t absbits[UDYN_BYTES(ABS_MAX)];
    uint8_t mscbits[UDYN_BYTES(MSC_MAX)];
    uint8_t propbits[UDYN_BYTES(INPUT_PROP_MAX)];
    uint8_t unused; /* what absinfo is aligned by */
    struct input_absinfo absinfo[ABS_CNT];
    uint32_t event_size;
    char uniq[UDYN_UNIQ_LEN];
} udyn_desc_t;

/* One app's open of /dev/uinput: the fd it drives (one end of a socketpair
 * whose other end, peer_fd, is held here and never written, so the app's fd
 * polls idle and reads block or EAGAIN like a kernel uinput node with no
 * pending force-feedback requests), the device it builds through the setup
 * ioctls, and (after UI_DEV_CREATE) the listening socket and the thread that
 * fans its writes out to sibling readers. */
typedef struct {
    int token_fd;
    int peer_fd;
    pid_t owner;
    int created;
    int event_num;
    int listen_fd;
    int stop_pipe[2];
    pthread_t thread;
    int thread_started;
    int clients[UDYN_MAX_CLIENTS];
    int nclients;
    udyn_desc_t desc;
} udyn_creator_t;

/* The i386 and x86_64 struct input_event layouts, for translating a creator's
 * records into a reader of the other word size. */
typedef struct {
    int32_t sec;
    int32_t usec;
    uint16_t type;
    uint16_t code;
    int32_t value;
} sji_input_event32_t;

typedef struct {
    int64_t sec;
    int64_t usec;
    uint16_t type;
    uint16_t code;
    int32_t value;
} sji_input_event64_t;

#define SJI_MAX_EVENT_RECORD sizeof(sji_input_event64_t)
#define UDYN_READ_BATCH 64

/* One sibling process's open of a dynamic node: the socket to the creator, the
 * descriptor its EVIOCG* answers come from, and the creator's record size
 * (src_size) its stream is translated from. */
typedef struct {
    int fd;
    int event_num;
    udyn_desc_t desc;
    size_t src_size;
    unsigned char partial[SJI_MAX_EVENT_RECORD];
    size_t partial_len;
    clockid_t clock; /* What EVIOCSCLOCKID chose for the events' timestamps */
} udyn_consumer_t;

static udyn_creator_t udyn_creators[UDYN_MAX];
static udyn_consumer_t udyn_consumers[UDYN_MAX * 4];
static pthread_mutex_t udyn_mutex = PTHREAD_MUTEX_INITIALIZER;
static int udyn_inited;
/* Nonzero once any /dev/uinput handle exists, so the read/write/ioctl/close
 * hooks skip the table lookup entirely until an app actually creates one. */
static volatile int udyn_active;

/* Sets every slot fd to -1 once (static storage zero-inits, and 0 is a valid
 * fd). Holds udyn_mutex. */
static void udyn_init_locked(void) {
    if (udyn_inited) return;
    for (int i = 0; i < UDYN_MAX; i++) {
        udyn_creators[i].token_fd = -1;
        udyn_creators[i].peer_fd = -1;
        udyn_creators[i].listen_fd = -1;
        udyn_creators[i].stop_pipe[0] = udyn_creators[i].stop_pipe[1] = -1;
    }
    for (size_t i = 0; i < sizeof(udyn_consumers) / sizeof(udyn_consumers[0]); i++) {
        udyn_consumers[i].fd = -1;
    }
    udyn_inited = 1;
}

static void udyn_set_bit(uint8_t *arr, int bit, int max) {
    if (bit >= 0 && bit <= max) arr[bit / 8] |= (uint8_t)(1u << (bit % 8));
}

/* Holds udyn_mutex. */
static udyn_creator_t *udyn_creator_for_fd_locked(int fd) {
    if (!udyn_inited) return NULL;
    for (int i = 0; i < UDYN_MAX; i++)
        if (udyn_creators[i].token_fd == fd) return &udyn_creators[i];
    return NULL;
}
static udyn_consumer_t *udyn_consumer_for_fd_locked(int fd) {
    if (!udyn_inited) return NULL;
    for (size_t i = 0; i < sizeof(udyn_consumers) / sizeof(udyn_consumers[0]); i++)
        if (udyn_consumers[i].fd == fd) return &udyn_consumers[i];
    return NULL;
}

static int udyn_consumer_node(int fd, char *path, size_t len) {
    if (!udyn_active || fd < 0) return 0;
    pthread_mutex_lock(&udyn_mutex);
    udyn_consumer_t *co = udyn_consumer_for_fd_locked(fd);
    int num = co ? co->event_num : -1;
    pthread_mutex_unlock(&udyn_mutex);
    if (num < 0) return 0;
    snprintf(path, len, "/dev/input/event%d", num);
    return 1;
}

/* Drops client `idx` from a creator (holds udyn_mutex). */
static void udyn_drop_client_locked(udyn_creator_t *c, int idx) {
    real_close(c->clients[idx]);
    c->clients[idx] = c->clients[c->nclients - 1];
    c->nclients--;
}

/* What the accept thread of one created device works on: the descriptors are its own copy,
 * since a teardown clears the creator's before it joins the thread. */
typedef struct {
    udyn_creator_t *creator;
    int listen_fd;
    int stop_fd;
} udyn_server_t;

/* Accept loop for one created device; exits when the stop pipe is written on
 * UI_DEV_DESTROY or close(). */
static void *udyn_server_thread(void *arg) {
    udyn_server_t server = *(udyn_server_t *)arg;
    udyn_creator_t *c = server.creator;
    free(arg);
    for (;;) {
        struct pollfd pfds[2];
        pfds[0].fd = server.listen_fd; pfds[0].events = POLLIN; pfds[0].revents = 0;
        pfds[1].fd = server.stop_fd; pfds[1].events = POLLIN; pfds[1].revents = 0;
        int r = poll(pfds, 2, -1);
        if (r < 0) { if (errno == EINTR) continue; break; }
        if (pfds[1].revents & POLLIN) break;
        if (pfds[0].revents & POLLIN) {
            int cfd = accept4(server.listen_fd, NULL, NULL, SOCK_CLOEXEC);
            if (cfd < 0) continue;
            /* The socket directory can be shared with other accounts: only the
             * session's own user, or root, reads the events this device makes. */
            if (!peer_is_session_user(cfd)) { real_close(cfd); continue; }
            pthread_mutex_lock(&udyn_mutex);
            /* A device torn down meanwhile has handed its readers over to be closed. */
            if (c->listen_fd == server.listen_fd && c->nclients < UDYN_MAX_CLIENTS)
                c->clients[c->nclients++] = cfd;
            else real_close(cfd);
            pthread_mutex_unlock(&udyn_mutex);
        }
    }
    return NULL;
}

/* open("/dev/uinput"): a creator handle over one end of a socketpair (the app
 * ioctls and writes it; those are served here). The held peer end is never
 * written, so poll() on the handle stays idle and read() blocks, or fails with
 * EAGAIN under O_NONBLOCK, as a kernel uinput fd does with no force-feedback
 * request queued; an always-readable placeholder such as /dev/null would spin
 * an application that waits on it for those requests. Returns the fd or -1 on
 * error. */
static int udyn_open_creator(int flags) {
    int pair[2];
    int type = SOCK_STREAM | SOCK_CLOEXEC | ((flags & O_NONBLOCK) ? SOCK_NONBLOCK : 0);
    if (socketpair(AF_UNIX, type, 0, pair) != 0) { errno = ENODEV; return -1; }
    int fd = pair[0];
    pthread_mutex_lock(&udyn_mutex);
    udyn_init_locked();
    udyn_creator_t *c = NULL;
    for (int i = 0; i < UDYN_MAX; i++)
        if (udyn_creators[i].token_fd < 0) { c = &udyn_creators[i]; break; }
    if (!c) {
        pthread_mutex_unlock(&udyn_mutex);
        real_close(pair[0]); real_close(pair[1]);
        errno = ENFILE;
        return -1;
    }
    memset(c, 0, sizeof(*c));
    c->token_fd = fd;
    c->peer_fd = pair[1];
    c->owner = getpid();
    c->listen_fd = -1;
    c->stop_pipe[0] = c->stop_pipe[1] = -1;
    c->desc.magic = UDYN_DESC_MAGIC;
    c->desc.version = UDYN_DESC_VERSION;
    c->desc.event_size = (uint32_t)sizeof(struct input_event);
    c->desc.bustype = BUS_VIRTUAL;
    udyn_set_bit(c->desc.evbits, EV_SYN, EV_MAX);
    pthread_mutex_unlock(&udyn_mutex);
    udyn_active++;
    sji_log_info("Intercepted open(%s) as a virtual uinput device (fd %d).", UINPUT_DEV_PATH, fd);
    return fd;
}

/* Writes the descriptor atomically (temp file then rename) so a consumer never
 * reads a half-written one. */
static int udyn_write_desc(int num, const udyn_desc_t *d) {
    char path[320], tmp[400];
    udyn_desc_path(num, path, sizeof(path));
    snprintf(tmp, sizeof(tmp), "%s.tmp.%d", path, (int)getpid());
    int fd = real_open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    const char *p = (const char *)d;
    size_t left = sizeof(*d);
    int ok = 1;
    while (left) {
        ssize_t w = real_write(fd, p, left);
        if (w <= 0) { ok = 0; break; }
        p += w; left -= (size_t)w;
    }
    real_close(fd);
    if (!ok || rename(tmp, path) != 0) { unlink(tmp); return -1; }
    return 0;
}

/* Holds the socket directory's lock while a dynamic node is claimed, so two
 * creators, Selkies' server among them, never write the descriptor of one
 * number. Closing the descriptor, or dying, gives it up; -1 where the directory
 * cannot be opened. A claim takes a moment, so a lock still held after a second
 * is a stopped process's, and the claim goes on without it. */
static int udyn_lock_dir(const char *dir) {
    int fd = real_open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    for (int i = 0; fd >= 0 && i < 100 && flock(fd, LOCK_EX | LOCK_NB) != 0; i++)
        usleep(10 * 1000);
    return fd;
}

/* UI_DEV_CREATE: claim the first free dynamic node and start the accept thread.
 * The descriptor is written before the socket is bound, so whoever sees the
 * socket finds the identity behind it. Holds udyn_mutex. */
static int udyn_create_device_locked(udyn_creator_t *c) {
    if (c->created) return 0;
    char dir[sizeof(interposers[0].socket_path)];
    udyn_sock_dir(dir, sizeof(dir));
    if (!sock_dir_ready(dir)) {
        sji_log_error("Refusing socket directory %s: not a directory of this user's alone.", dir);
        errno = EACCES;
        return -1;
    }
    int listen_fd = -1, chosen = -1;
    char sock[PATH_MAX], desc[PATH_MAX];
    int lock = udyn_lock_dir(dir);
    for (int num = UDYN_EVENT_BASE; num < UDYN_EVENT_BASE + UDYN_MAX; num++) {
        /* A socket some creator accepts on means the number is taken; a stale
         * one from a dead creator is replaced, descriptor included. */
        if (udyn_node_accepting(num)) continue;
        udyn_sock_path(num, sock, sizeof(sock));
        udyn_desc_path(num, desc, sizeof(desc));
        unlink(sock);
        if (udyn_write_desc(num, &c->desc) != 0) continue;
        int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        struct sockaddr_un addr;
        memset(&addr, 0, sizeof(addr));
        addr.sun_family = AF_UNIX;
        strncpy(addr.sun_path, sock, sizeof(addr.sun_path) - 1);
        if (fd >= 0 && bind(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
            if (listen(fd, 8) == 0) { listen_fd = fd; chosen = num; break; }
            unlink(sock);
        }
        if (fd >= 0) real_close(fd);
        unlink(desc);
    }
    if (lock >= 0) real_close(lock);
    if (listen_fd < 0) { errno = ENOSPC; return -1; }

    if (pipe2(c->stop_pipe, O_CLOEXEC) != 0) {
        unlink(desc); unlink(sock); real_close(listen_fd); errno = EIO; return -1;
    }
    c->listen_fd = listen_fd; c->event_num = chosen; c->created = 1;
    udyn_server_t *server = malloc(sizeof(*server));
    if (server) *server = (udyn_server_t){ c, listen_fd, c->stop_pipe[0] };
    if (!server || pthread_create(&c->thread, NULL, udyn_server_thread, server) != 0) {
        free(server);
        real_close(c->stop_pipe[0]); real_close(c->stop_pipe[1]);
        c->stop_pipe[0] = c->stop_pipe[1] = -1;
        unlink(desc); unlink(sock);
        real_close(listen_fd); c->listen_fd = -1; c->created = 0;
        errno = EIO; return -1;
    }
    c->thread_started = 1;
    sji_log_info("Virtual uinput device created as /dev/input/event%d ('%s').", chosen, c->desc.name);
    return 0;
}

/* Tears the created device down and clears its created-state fields, keeping
 * token_fd. Enter holding udyn_mutex; the join and unlinks run unlocked and the
 * lock is held again on return. A process forked from the creator (one closing
 * its inherited fds before exec) holds only copies of the descriptors: the
 * accept thread and the device belong to the creator, so it closes its copies
 * and leaves the thread, the socket and the descriptor file alone. */
static void udyn_destroy_created(udyn_creator_t *c) {
    if (!c->created) return;
    int num = c->event_num, listen_fd = c->listen_fd;
    int sp0 = c->stop_pipe[0], sp1 = c->stop_pipe[1];
    pthread_t th = c->thread;
    int started = c->thread_started;
    int clients[UDYN_MAX_CLIENTS];
    int nclients = c->nclients;
    int inherited = c->owner != getpid();
    memcpy(clients, c->clients, sizeof(int) * (size_t)nclients);
    c->created = 0; c->listen_fd = -1; c->thread_started = 0;
    c->stop_pipe[0] = c->stop_pipe[1] = -1; c->nclients = 0;
    pthread_mutex_unlock(&udyn_mutex);

    if (inherited) {
        for (int i = 0; i < nclients; i++) real_close(clients[i]);
        if (sp0 >= 0) real_close(sp0);
        if (sp1 >= 0) real_close(sp1);
        if (listen_fd >= 0) real_close(listen_fd);
        pthread_mutex_lock(&udyn_mutex);
        return;
    }
    if (started && sp1 >= 0) { char b = 1; ssize_t w = real_write(sp1, &b, 1); (void)w; pthread_join(th, NULL); }
    for (int i = 0; i < nclients; i++) real_close(clients[i]);
    if (sp0 >= 0) real_close(sp0);
    if (sp1 >= 0) real_close(sp1);
    /* The number is another creator's once its socket refuses or is gone, so
     * nothing of it is touched after that. */
    char sock[PATH_MAX], desc[PATH_MAX];
    udyn_sock_path(num, sock, sizeof(sock));
    udyn_desc_path(num, desc, sizeof(desc));
    unlink(desc); unlink(sock);
    if (listen_fd >= 0) real_close(listen_fd);
    pthread_mutex_lock(&udyn_mutex);
}

/* Setup ioctls and UI_DEV_CREATE/DESTROY on a creator fd. Holds udyn_mutex. */
static int udyn_creator_ioctl(udyn_creator_t *c, ioctl_request_t request, void *arg) {
    int bit = (int)(intptr_t)arg;
    switch (request) {
        case UI_SET_EVBIT:   udyn_set_bit(c->desc.evbits, bit, EV_MAX); return 0;
        case UI_SET_KEYBIT:  udyn_set_bit(c->desc.keybits, bit, KEY_MAX); return 0;
        case UI_SET_RELBIT:  udyn_set_bit(c->desc.relbits, bit, REL_MAX); return 0;
        case UI_SET_ABSBIT:  udyn_set_bit(c->desc.absbits, bit, ABS_MAX); return 0;
        case UI_SET_MSCBIT:  udyn_set_bit(c->desc.mscbits, bit, MSC_MAX); return 0;
        case UI_SET_PROPBIT: udyn_set_bit(c->desc.propbits, bit, INPUT_PROP_MAX); return 0;
        case UI_DEV_CREATE:  return udyn_create_device_locked(c);
        case UI_DEV_DESTROY: udyn_destroy_created(c); return 0;
        default: break;
    }
    if (!arg) return 0;
    if (request == UI_DEV_SETUP) {
        const struct uinput_setup *s = arg;
        c->desc.bustype = s->id.bustype; c->desc.vendor = s->id.vendor;
        c->desc.product = s->id.product; c->desc.version_id = s->id.version;
        memcpy(c->desc.name, s->name, sizeof(c->desc.name) - 1);
        c->desc.name[sizeof(c->desc.name) - 1] = '\0';
        return 0;
    }
    if (request == UI_ABS_SETUP) {
        const struct uinput_abs_setup *s = arg;
        if (s->code < ABS_CNT) c->desc.absinfo[s->code] = s->absinfo;
        return 0;
    }
    if (_IOC_NR(request) == _IOC_NR(UI_GET_SYSNAME(0))) {
        size_t len = _IOC_SIZE(request);
        if (len == 0) return 0;
        snprintf((char *)arg, len, "event%d", c->created ? c->event_num : -1);
        return 0;
    }
    if (request == UI_GET_VERSION) { *(unsigned int *)arg = 5; return 0; }
    /* UI_SET_PHYS, force-feedback upload/erase, and other setup calls: accepted. */
    return 0;
}

#define UDYN_SEND_COMPLETE_MS 50

/* Sends one creator write to a reader without letting a reader that stopped
 * reading block the creator: when nothing fits (its buffer is full) that reader
 * skips this write with every record still whole, and a short send is completed
 * within UDYN_SEND_COMPLETE_MS, since a reader left mid-record would misread
 * every record after it. Returns 0 when the reader has to be dropped: it is
 * gone, or the remainder could not be completed. */
static int udyn_send_whole(int fd, const void *buf, size_t count) {
    ssize_t w = send(fd, buf, count, MSG_NOSIGNAL | MSG_DONTWAIT);
    if (w < 0) return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR;
    size_t sent = (size_t)w;
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    while (sent < count) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        long elapsed_ms = (now.tv_sec - start.tv_sec) * 1000L + (now.tv_nsec - start.tv_nsec) / 1000000L;
        if (elapsed_ms >= UDYN_SEND_COMPLETE_MS) return 0;
        struct pollfd pfd = { fd, POLLOUT, 0 };
        if (poll(&pfd, 1, (int)(UDYN_SEND_COMPLETE_MS - elapsed_ms)) < 0 && errno != EINTR) return 0;
        w = send(fd, (const char *)buf + sent, count - sent, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (w > 0) sent += (size_t)w;
        else if (w < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) return 0;
    }
    return 1;
}

/* Legacy identity write (uinput_user_dev) before CREATE, else fan the event
 * records out to every connected reader. Holds udyn_mutex. */
static ssize_t udyn_creator_write(udyn_creator_t *c, const void *buf, size_t count) {
    if (!c->created && count == sizeof(struct uinput_user_dev)) {
        const struct uinput_user_dev *u = buf;
        memcpy(c->desc.name, u->name, sizeof(c->desc.name) - 1);
        c->desc.name[sizeof(c->desc.name) - 1] = '\0';
        c->desc.bustype = u->id.bustype; c->desc.vendor = u->id.vendor;
        c->desc.product = u->id.product; c->desc.version_id = u->id.version;
        for (int a = 0; a < ABS_CNT; a++) {
            c->desc.absinfo[a].minimum = u->absmin[a];
            c->desc.absinfo[a].maximum = u->absmax[a];
            c->desc.absinfo[a].fuzz = u->absfuzz[a];
            c->desc.absinfo[a].flat = u->absflat[a];
        }
        return (ssize_t)count;
    }
    if (!c->created) { errno = EINVAL; return -1; }
    /* Whole records, stamped now whatever the application wrote there, as the
     * kernel's uinput does. */
    struct input_event ev[UDYN_READ_BATCH];
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    for (size_t left = count / sizeof(ev[0]), n; left; left -= n) {
        n = left < UDYN_READ_BATCH ? left : UDYN_READ_BATCH;
        memcpy(ev, buf, n * sizeof(ev[0]));
        buf = (const char *)buf + n * sizeof(ev[0]);
        for (size_t i = 0; i < n; i++) {
            ev[i].input_event_sec = now.tv_sec;
            ev[i].input_event_usec = now.tv_nsec / 1000;
        }
        for (int i = c->nclients - 1; i >= 0; i--) {
            if (!udyn_send_whole(c->clients[i], ev, n * sizeof(ev[0]))) udyn_drop_client_locked(c, i);
        }
    }
    return (ssize_t)count;
}

/* open("/dev/input/eventN") for a live dynamic node: read its descriptor, then
 * connect to the creator's socket. Returns the socket fd, or -2 to fall through
 * to the real open (no such dynamic node, or its descriptor is not ready). */
static int udyn_open_consumer(const char *path, int flags) {
    int num = udyn_index_for_path(path);
    if (num < 0 || !udyn_node_live(num)) return -2;

    udyn_desc_t desc;
    memset(&desc, 0, sizeof(desc));
    char dpath[PATH_MAX];
    udyn_desc_path(num, dpath, sizeof(dpath));
    int dfd = real_open(dpath, O_RDONLY | O_CLOEXEC);
    if (dfd < 0) return -2;
    if (!file_is_session_users(dfd)) {
        sji_log_error("Refusing virtual uinput device %d: another user wrote its descriptor.", num);
        real_close(dfd);
        return -2;
    }
    char *p = (char *)&desc;
    size_t got = 0;
    while (got < sizeof(desc)) {
        ssize_t r = real_read(dfd, p + got, sizeof(desc) - got);
        if (r <= 0) break;
        got += (size_t)r;
    }
    real_close(dfd);
    if (got < offsetof(udyn_desc_t, event_size) || desc.magic != UDYN_DESC_MAGIC) return -2;
    size_t src_size = sizeof(struct input_event);
    if (desc.version >= 2 && got >= offsetof(udyn_desc_t, uniq) &&
        (desc.event_size == sizeof(sji_input_event32_t) || desc.event_size == sizeof(sji_input_event64_t))) {
        src_size = desc.event_size;
    }
    if (desc.version < 3 || got < sizeof(desc)) desc.uniq[0] = '\0';
    desc.uniq[UDYN_UNIQ_LEN - 1] = '\0';

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) { errno = EIO; return -1; }
    char sock[PATH_MAX];
    udyn_sock_path(num, sock, sizeof(sock));
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, sock, sizeof(addr.sun_path) - 1);
    /* A node appears as its socket is bound, a moment before its creator listens on it, so
     * a refusal is a dead creator's only once it lasts. */
    int rc;
    for (int i = 0; (rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr))) < 0 &&
                    errno == ECONNREFUSED && i < 10; i++)
        usleep(2 * 1000);
    if (rc < 0) { real_close(fd); return -2; }
    if (!peer_is_session_user(fd)) {
        sji_log_error("Refusing virtual uinput device %d: another user serves it.", num);
        real_close(fd);
        return -2;
    }
    if (flags & O_NONBLOCK) make_socket_nonblocking(fd);

    pthread_mutex_lock(&udyn_mutex);
    udyn_init_locked();
    udyn_consumer_t *co = NULL;
    for (size_t i = 0; i < sizeof(udyn_consumers) / sizeof(udyn_consumers[0]); i++)
        if (udyn_consumers[i].fd < 0) { co = &udyn_consumers[i]; break; }
    if (!co) { pthread_mutex_unlock(&udyn_mutex); real_close(fd); errno = ENFILE; return -1; }
    memset(co, 0, sizeof(*co));
    co->fd = fd; co->event_num = num; co->desc = desc; co->src_size = src_size;
    pthread_mutex_unlock(&udyn_mutex);
    udyn_active++;
    sji_log_info("Opened virtual uinput device /dev/input/event%d ('%s') as fd %d.", num, desc.name, fd);
    return fd;
}

/* Answers a consumer's EVIOCG* from the descriptor, mirroring a real evdev node. */
static int udyn_consumer_ioctl(udyn_consumer_t *co, ioctl_request_t request, void *arg) {
    const udyn_desc_t *d = &co->desc;
    unsigned int nr = _IOC_NR(request);
    size_t len = _IOC_SIZE(request);
    if (_IOC_TYPE(request) != 'E') { errno = ENOTTY; return -1; }

    if (nr == _IOC_NR(EVIOCGVERSION)) { if (arg && len >= sizeof(int)) { *(int *)arg = 0x010001; return 0; } errno = EFAULT; return -1; }
    if (nr == _IOC_NR(EVIOCGID)) {
        if (!arg || len < sizeof(struct input_id)) { errno = EFAULT; return -1; }
        struct input_id *id = arg;
        id->bustype = d->bustype; id->vendor = d->vendor; id->product = d->product; id->version = d->version_id;
        return 0;
    }
    if (nr == _IOC_NR(EVIOCGNAME(0))) {
        if (!arg || len == 0) { errno = EFAULT; return -1; }
        snprintf((char *)arg, len, "%s", d->name);
        return (int)strlen((char *)arg);
    }
    if (nr == _IOC_NR(EVIOCGPHYS(0))) {
        if (!arg || len == 0) { errno = EFAULT; return -1; }
        snprintf((char *)arg, len, "selkies/virtinput/event%d", co->event_num);
        return (int)strlen((char *)arg);
    }
    if (nr == _IOC_NR(EVIOCGUNIQ(0))) {
        if (!arg || len == 0) { errno = EFAULT; return -1; }
        if (d->uniq[0]) snprintf((char *)arg, len, "%s", d->uniq);
        else snprintf((char *)arg, len, "SUIN%04d", co->event_num);
        return (int)strlen((char *)arg);
    }
    if (nr == _IOC_NR(EVIOCGPROP(0))) {
        if (!arg || len == 0) { errno = EFAULT; return -1; }
        size_t n = len < sizeof(d->propbits) ? len : sizeof(d->propbits);
        memcpy(arg, d->propbits, n);
        return (int)n;
    }
    if (nr >= _IOC_NR(EVIOCGBIT(0, 0)) && nr < _IOC_NR(EVIOCGBIT(EV_MAX, 0))) {
        if (!arg || len == 0) { errno = EFAULT; return -1; }
        unsigned int ev = nr - _IOC_NR(EVIOCGBIT(0, 0));
        const uint8_t *src = NULL; size_t sz = 0;
        switch (ev) {
            case 0:      src = d->evbits;  sz = sizeof(d->evbits);  break;
            case EV_KEY: src = d->keybits; sz = sizeof(d->keybits); break;
            case EV_REL: src = d->relbits; sz = sizeof(d->relbits); break;
            case EV_ABS: src = d->absbits; sz = sizeof(d->absbits); break;
            case EV_MSC: src = d->mscbits; sz = sizeof(d->mscbits); break;
            default: memset(arg, 0, len); return (int)len;
        }
        size_t n = len < sz ? len : sz;
        memcpy(arg, src, n);
        if (n < len) memset((char *)arg + n, 0, len - n);
        return (int)n;
    }
    if (nr >= _IOC_NR(EVIOCGABS(0)) && nr < (_IOC_NR(EVIOCGABS(0)) + ABS_CNT)) {
        if (!arg || len < sizeof(struct input_absinfo)) { errno = EFAULT; return -1; }
        unsigned int code = nr - _IOC_NR(EVIOCGABS(0));
        *(struct input_absinfo *)arg = d->absinfo[code];
        return 0;
    }
    if (nr == _IOC_NR(EVIOCGKEY(0)) || nr == _IOC_NR(EVIOCGLED(0)) ||
        nr == _IOC_NR(EVIOCGSW(0))) {
        if (arg && len > 0) memset(arg, 0, len);
        return (int)len;
    }
    if (nr == _IOC_NR(EVIOCGRAB) || nr == _IOC_NR(EVIOCREVOKE)) return 0;
    if (nr == _IOC_NR(EVIOCSCLOCKID)) {
        int clock = arg ? *(int *)arg : -1;
        if (clock != CLOCK_REALTIME && clock != CLOCK_MONOTONIC && clock != CLOCK_BOOTTIME) {
            errno = EINVAL;
            return -1;
        }
        co->clock = clock;
        return 0;
    }
    errno = ENOTTY;
    return -1;
}

/* Moves the timestamps of `n` records from the real time a creator stamps to
 * the clock the reader chose. */
static void udyn_retime_events(struct input_event *ev, size_t n, clockid_t clock) {
    if (clock == CLOCK_REALTIME) return;
    struct timespec real, own;
    clock_gettime(CLOCK_REALTIME, &real);
    clock_gettime(clock, &own);
    long long off = (own.tv_sec - real.tv_sec) * 1000000LL + (own.tv_nsec - real.tv_nsec) / 1000;
    for (size_t i = 0; i < n; i++) {
        long long at = ev[i].input_event_sec * 1000000LL + ev[i].input_event_usec + off;
        ev[i].input_event_sec = at / 1000000;
        ev[i].input_event_usec = at % 1000000;
    }
}

/* Copies `n` records of `src_size` bytes from `src` into `dst` as this
 * process's struct input_event, widening or narrowing the timestamp between
 * the i386 and x86_64 layouts. Returns `n`. */
static size_t udyn_translate_events(const unsigned char *src, size_t n, size_t src_size, void *dst) {
    struct input_event *out = dst;
    if (src_size == sizeof(struct input_event)) {
        memcpy(dst, src, n * src_size);
        return n;
    }
    for (size_t i = 0; i < n; i++) {
        struct input_event ev;
        memset(&ev, 0, sizeof(ev));
        if (src_size == sizeof(sji_input_event32_t)) {
            sji_input_event32_t in;
            memcpy(&in, src + i * src_size, sizeof(in));
            ev.input_event_sec = in.sec; ev.input_event_usec = in.usec;
            ev.type = in.type; ev.code = in.code; ev.value = in.value;
        } else {
            sji_input_event64_t in;
            memcpy(&in, src + i * src_size, sizeof(in));
            ev.input_event_sec = (long)in.sec; ev.input_event_usec = (long)in.usec;
            ev.type = in.type; ev.code = in.code; ev.value = in.value;
        }
        memcpy(out + i, &ev, sizeof(ev));
    }
    return n;
}

/* Reads whole records from a consumer socket in the creator's layout, stashing
 * a trailing partial, and hands them over as this process's struct input_event.
 * Blocking reads loop until at least one whole record or EOF/error. */
static ssize_t udyn_consumer_read(udyn_consumer_t *co, void *buf, size_t count) {
    const size_t esz = sizeof(struct input_event);
    const size_t ssz = co->src_size;
    if (count < esz) { errno = EINVAL; return -1; }
    int nonblock = 0;
    int fl = fcntl(co->fd, F_GETFL, 0);
    if (fl != -1) nonblock = (fl & O_NONBLOCK) != 0;

    size_t records = count / esz;
    if (records > UDYN_READ_BATCH) records = UDYN_READ_BATCH;
    const size_t want = records * ssz;
    unsigned char raw[UDYN_READ_BATCH * SJI_MAX_EVENT_RECORD];
    size_t have = 0;
    if (co->partial_len) { memcpy(raw, co->partial, co->partial_len); have = co->partial_len; co->partial_len = 0; }

    for (;;) {
        size_t whole = (have / ssz) * ssz;
        if (whole > 0) {
            size_t leftover = have - whole;
            if (leftover) { memcpy(co->partial, raw + whole, leftover); co->partial_len = leftover; }
            size_t n = udyn_translate_events(raw, whole / ssz, ssz, buf);
            udyn_retime_events(buf, n, co->clock);
            return (ssize_t)(n * esz);
        }
        ssize_t r = recv(co->fd, raw + have, want - have, 0);
        if (r > 0) { have += (size_t)r; continue; }
        if (r == 0) {
            if (have) { memcpy(co->partial, raw, have); co->partial_len = have; }
            return 0;
        }
        if (errno == EINTR) continue;
        if ((errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (have) { memcpy(co->partial, raw, have); co->partial_len = have; }
            if (nonblock) return -1;
            struct pollfd pfd = { co->fd, POLLIN, 0 };
            if (poll(&pfd, 1, -1) < 0 && errno != EINTR) return -1;
            if (co->partial_len) { memcpy(raw, co->partial, co->partial_len); have = co->partial_len; co->partial_len = 0; }
            continue;
        }
        return -1;
    }
}

/**
 * Shared body of the open wrappers: a matched device gets its own socket
 * connection, built unlocked on a private fd (the connect can block on its
 * timeout and would stall every other interposed call) and published into the
 * handle table under the lock once configured.
 *
 * @return The socket fd; -1 with errno EIO (connect failed) or EMFILE (handle
 *         table full); -2 when the path is not interposed and the caller uses
 *         the real open (a NULL path included, for the real EFAULT).
 */
static int common_open_logic(const char *pathname, int flags, js_interposer_t **found_interposer_ptr) {
    *found_interposer_ptr = NULL;

    if (pathname == NULL) {
        return -2;
    }

    if (strcmp(pathname, UINPUT_DEV_PATH) == 0) {
        /* A writable kernel node is opened for real; only its absence falls to
         * the in-process emulation, so a bare-metal host is never interposed. */
        if (real_access && real_access(UINPUT_DEV_PATH, W_OK) == 0) {
            return -2;
        }
        return udyn_open_creator(flags);
    }
    {
        int ufd = udyn_open_consumer(pathname, flags);
        if (ufd != -2) {
            return ufd;
        }
    }

    /* Unlocked: the name fields are set at static initialization and never mutated. */
    js_interposer_t *interposer = NULL;
    for (size_t i = 0; i < NUM_INTERPOSERS(); i++) {
        if (strcmp(pathname, interposers[i].open_dev_name) == 0) {
            interposer = &interposers[i];
            break;
        }
    }
    if (interposer == NULL) {
        return -2;
    }
    *found_interposer_ptr = interposer;

    js_config_t pending_config;
    memset(&pending_config, 0, sizeof(pending_config));
    int new_fd = connect_interposer_socket(interposer->socket_path, &pending_config);
    if (new_fd == -1) {
        sji_log_error("Failed to establish socket connection for %s.", pathname);
        errno = EIO;
        return -1;
    }

    if (flags & O_NONBLOCK) {
        sji_log_info("Application opened %s with O_NONBLOCK. Setting socket fd %d to non-blocking.",
                     pathname, new_fd);
        if (make_socket_nonblocking(new_fd) == -1) {
            sji_log_warn("Failed to make socket fd %d non-blocking for %s as requested by app. Socket may remain blocking.",
                          new_fd, pathname);
        }
    }

    pthread_mutex_lock(&interposers_mutex);
    if (interposer->handle_count >= SJI_MAX_HANDLES_PER_DEVICE) {
        pthread_mutex_unlock(&interposers_mutex);
        real_close(new_fd);
        sji_log_error("open for %s rejected: device already has the maximum of %d open handles.",
                      pathname, SJI_MAX_HANDLES_PER_DEVICE);
        errno = EMFILE;
        return -1;
    }
    /* The entry may hold a copy of a handle moved out of it at a close; a new
     * handle starts with no stash and no effects. */
    memset(&interposer->handles[interposer->handle_count], 0, sizeof(sji_handle_t));
    interposer->handles[interposer->handle_count].fd = new_fd;
    interposer->handles[interposer->handle_count].open_flags = flags;
    interposer->handle_count++;
    atomic_fetch_add_explicit(&interposed_handles_open, 1, memory_order_release);
    interposer->js_config = pending_config;
    int open_handles = interposer->handle_count;
    pthread_mutex_unlock(&interposers_mutex);

    /* Gated so the success path makes no extra syscall and leaves errno alone when
     * logging is off. */
    int sock_flags = g_sji_log_enabled ? fcntl(new_fd, F_GETFL, 0) : 0;
    sji_log_info("Successfully interposed 'open' for %s (app_flags=0x%x), socket_fd: %d (%d handle(s) open). Socket flags: 0x%x",
                 pathname, flags, new_fd, open_handles, sock_flags);
    return new_fd;
}

/* Device paths get a socket handle from common_open_logic(); everything else
 * goes to the real open(), with the mode argument pulled only when NEEDS_MODE. */
int open(const char *pathname, int flags, ...) {
    if (load_real_func(&real_open, "open") < 0) {
        errno = EFAULT;
        return -1;
    }

    js_interposer_t *interposer = NULL;
    int result_fd = common_open_logic(pathname, flags, &interposer);

    if (result_fd == -2) {
        if (NEEDS_MODE(flags)) {
            va_list args;
            va_start(args, flags);
            mode_t mode = va_arg(args, mode_t);
            va_end(args);
            result_fd = real_open(pathname, flags, mode);
        } else {
            result_fd = real_open(pathname, flags);
        }
    }
    return result_fd;
}

#ifdef open64
#undef open64
#endif

/* As open(); falls back to the real open() when no real open64 exists. */
int open64(const char *pathname, int flags, ...) {
    if (load_real_func(&real_open64, "open64") < 0) {
        if (load_real_func(&real_open, "open") < 0) {
            errno = EFAULT;
            return -1;
        }
    }

    js_interposer_t *interposer = NULL;
    int result_fd = common_open_logic(pathname, flags, &interposer);

    if (result_fd == -2) {
        if (NEEDS_MODE(flags)) {
            va_list args;
            va_start(args, flags);
            mode_t mode = va_arg(args, mode_t);
            va_end(args);

            if (real_open64) {
                result_fd = real_open64(pathname, flags, mode);
            } else {
                result_fd = real_open(pathname, flags, mode);
            }
        } else {
            if (real_open64) {
                result_fd = real_open64(pathname, flags);
            } else {
                result_fd = real_open(pathname, flags);
            }
        }
    }
    return result_fd;
}

/**
 * The path the openat family matches against the device names: `pathname`
 * itself, or, when it is relative to a directory fd, that directory's path
 * from /proc/self/fd joined with it, written into `full`. Only the match uses
 * the result; the real call receives the original arguments.
 */
static const char *resolve_at_path(int dirfd, const char *pathname, char *full, size_t full_len) {
    if (!pathname || pathname[0] == '/' || dirfd == AT_FDCWD) {
        return pathname;
    }
    char procfd[64];
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", dirfd);
    ssize_t len = readlink(procfd, full, full_len - 1);
    if (len <= 0 || (size_t)len >= full_len - 1) {
        return pathname;
    }
    full[len] = '\0'; /* readlink leaves the string unterminated */
    int written = snprintf(full + len, full_len - (size_t)len, "/%s", pathname);
    if (written <= 0 || (size_t)written >= full_len - (size_t)len) {
        return pathname;
    }
    return full;
}

/* As open(), with a relative path resolved against dirfd for the device match. */
int openat(int dirfd, const char *pathname, int flags, ...) {
    if (load_real_func(&real_openat, "openat") < 0) {
        errno = EFAULT;
        return -1;
    }

    char full_path[4096];
    const char *check_path = resolve_at_path(dirfd, pathname, full_path, sizeof(full_path));

    js_interposer_t *interposer = NULL;
    int result_fd = common_open_logic(check_path, flags, &interposer);

    if (result_fd == -2) {
        if (NEEDS_MODE(flags)) {
            va_list args;
            va_start(args, flags);
            mode_t mode = va_arg(args, mode_t);
            va_end(args);
            result_fd = real_openat(dirfd, pathname, flags, mode);
        } else {
            result_fd = real_openat(dirfd, pathname, flags);
        }
    }
    return result_fd;
}

#ifdef openat64
#undef openat64
#endif

/* As openat(); falls back to the real openat() when no real openat64 exists. */
int openat64(int dirfd, const char *pathname, int flags, ...) {
    if (load_real_func(&real_openat64, "openat64") < 0) {
        if (load_real_func(&real_openat, "openat") < 0) {
            errno = EFAULT;
            return -1;
        }
    }

    char full_path[4096];
    const char *check_path = resolve_at_path(dirfd, pathname, full_path, sizeof(full_path));

    js_interposer_t *interposer = NULL;
    int result_fd = common_open_logic(check_path, flags, &interposer);

    if (result_fd == -2) {
        if (NEEDS_MODE(flags)) {
            va_list args;
            va_start(args, flags);
            mode_t mode = va_arg(args, mode_t);
            va_end(args);

            if (real_openat64) {
                result_fd = real_openat64(dirfd, pathname, flags, mode);
            } else {
                result_fd = real_openat(dirfd, pathname, flags, mode);
            }
        } else {
            if (real_openat64) {
                result_fd = real_openat64(dirfd, pathname, flags);
            } else {
                result_fd = real_openat(dirfd, pathname, flags);
            }
        }
    }
    return result_fd;
}

#ifdef __GLIBC__
/* The fortified two-argument open family (see real___open_2 above): the same
 * device match, the real checked entry point otherwise. */
int __open_2(const char *file, int oflag) {
    if (load_real_func(&real___open_2, "__open_2") < 0) {
        errno = EFAULT;
        return -1;
    }
    js_interposer_t *interposer = NULL;
    int fd = common_open_logic(file, oflag, &interposer);
    return fd != -2 ? fd : real___open_2(file, oflag);
}

int __open64_2(const char *file, int oflag) {
    if (load_real_func(&real___open64_2, "__open64_2") < 0) {
        errno = EFAULT;
        return -1;
    }
    js_interposer_t *interposer = NULL;
    int fd = common_open_logic(file, oflag, &interposer);
    return fd != -2 ? fd : real___open64_2(file, oflag);
}

int __openat_2(int dirfd, const char *file, int oflag) {
    if (load_real_func(&real___openat_2, "__openat_2") < 0) {
        errno = EFAULT;
        return -1;
    }
    char full_path[4096];
    js_interposer_t *interposer = NULL;
    int fd = common_open_logic(resolve_at_path(dirfd, file, full_path, sizeof(full_path)), oflag, &interposer);
    return fd != -2 ? fd : real___openat_2(dirfd, file, oflag);
}

int __openat64_2(int dirfd, const char *file, int oflag) {
    if (load_real_func(&real___openat64_2, "__openat64_2") < 0) {
        errno = EFAULT;
        return -1;
    }
    char full_path[4096];
    js_interposer_t *interposer = NULL;
    int fd = common_open_logic(resolve_at_path(dirfd, file, full_path, sizeof(full_path)), oflag, &interposer);
    return fd != -2 ? fd : real___openat64_2(dirfd, file, oflag);
}
#endif

/* An interposed handle is retired from its device's table and its own socket
 * closed; other handles of the device are unaffected, and the last one to go
 * clears the cached config. */

/* Hotplug for scanners that watch /dev/input themselves (SDL without udev,
 * GLFW-style pollers): a watch an application puts on /dev/input is shadowed
 * by one on the socket directory, and the records that watch produces are
 * rewritten in read() into what the application asked for — the socket
 * "selkies_event1000.sock" appearing or vanishing becomes "event1000" under
 * its own watch descriptor. Only evdev slots surface, as in the listing; the
 * kernel's own readiness applies, since the records are real. */
typedef struct {
    int used;
    int fd;
    int app_wd;
    int sock_wd;
} sji_inotify_watch_t;

#define SJI_MAX_INOTIFY_WATCHES 16
static sji_inotify_watch_t inotify_watches[SJI_MAX_INOTIFY_WATCHES];
static pthread_mutex_t inotify_mutex = PTHREAD_MUTEX_INITIALIZER;

/* Shadow watches in use; read lock-free by the fd hooks so a process with none,
 * which is every process not watching /dev/input, never takes inotify_mutex. */
static atomic_int inotify_watches_used = 0;

/* The evdev node basename whose socket basename is `name` (a fixed slot's, or
 * selkies_event<N>.sock or .desc of an app-created node), NULL for any other
 * name (a js socket included). An app-created node's descriptor is renamed into
 * place before its socket is bound, so its watcher is told of it twice and the
 * second, the socket's, is when the node can be opened. A dynamic name is returned in per-thread storage valid
 * until the next call. */
static const char *ev_node_for_socket_name(const char *name) {
    for (int i = 0; i < NUM_EV_INTERPOSERS; i++) {
        const char *sock = interposers[NUM_JS_INTERPOSERS + i].socket_path;
        const char *slash = strrchr(sock, '/');
        if (strcmp(name, slash ? slash + 1 : sock) == 0) return ev_slot_basename(i);
    }
    static __thread char dyn_node[32];
    int num = -1, consumed = 0;
    if (sscanf(name, "selkies_event%d%n", &num, &consumed) == 1 &&
        (strcmp(name + consumed, ".sock") == 0 || strcmp(name + consumed, ".desc") == 0) &&
        num >= UDYN_EVENT_BASE && num < UDYN_EVENT_BASE + UDYN_MAX) {
        snprintf(dyn_node, sizeof(dyn_node), "event%d", num);
        return dyn_node;
    }
    return NULL;
}

/* Whether `fd` carries a shadowed /dev/input watch. */
static int inotify_fd_tracked(int fd) {
    int tracked = 0;
    if (atomic_load_explicit(&inotify_watches_used, memory_order_acquire) == 0) {
        return 0;
    }
    pthread_mutex_lock(&inotify_mutex);
    for (int i = 0; i < SJI_MAX_INOTIFY_WATCHES; i++) {
        if (inotify_watches[i].used && inotify_watches[i].fd == fd) {
            tracked = 1;
            break;
        }
    }
    pthread_mutex_unlock(&inotify_mutex);
    return tracked;
}

/* Drops every shadow watch of `fd`; the kernel releases the watches with the fd. */
static void inotify_forget_fd(int fd) {
    if (atomic_load_explicit(&inotify_watches_used, memory_order_acquire) == 0) {
        return;
    }
    pthread_mutex_lock(&inotify_mutex);
    for (int i = 0; i < SJI_MAX_INOTIFY_WATCHES; i++) {
        if (inotify_watches[i].used && inotify_watches[i].fd == fd) {
            inotify_watches[i].used = 0;
            atomic_fetch_sub_explicit(&inotify_watches_used, 1, memory_order_release);
        }
    }
    pthread_mutex_unlock(&inotify_mutex);
}

int inotify_add_watch(int fd, const char *pathname, uint32_t mask) {
    if (load_real_func(&real_inotify_add_watch, "inotify_add_watch") < 0) {
        errno = EFAULT;
        return -1;
    }
    int wd = real_inotify_add_watch(fd, pathname, mask);
    if (wd < 0 || !is_dev_input_dir(pathname)) return wd;
    uint32_t wanted = mask & (IN_CREATE | IN_DELETE | IN_MOVED_TO | IN_MOVED_FROM);
    if (!wanted) return wd;
    char dir[sizeof(interposers[0].socket_path)];
    udyn_sock_dir(dir, sizeof(dir));
    if (is_dev_input_dir(dir)) return wd;
    int saved = errno, err = EACCES, sock_wd = -1;
    if (sock_dir_ready(dir)) {
        sock_wd = real_inotify_add_watch(fd, dir, wanted | IN_ONLYDIR);
        err = errno;
    }
    errno = saved;
    if (sock_wd < 0) {
        sji_log_error("inotify watch on %s failed: %s; no hotplug for the /dev/input watch on fd %d.",
                      dir, strerror(err), fd);
        return wd;
    }
    pthread_mutex_lock(&inotify_mutex);
    sji_inotify_watch_t *free_slot = NULL;
    for (int i = 0; i < SJI_MAX_INOTIFY_WATCHES; i++) {
        sji_inotify_watch_t *w = &inotify_watches[i];
        if (w->used && w->fd == fd && w->app_wd == wd) {
            /* The kernel returns the same wd for a re-added path; the shadow
             * is one watch too, so keep the existing pair. */
            free_slot = NULL;
            break;
        }
        if (!w->used && !free_slot) free_slot = w;
    }
    if (free_slot) {
        free_slot->used = 1;
        atomic_fetch_add_explicit(&inotify_watches_used, 1, memory_order_release);
        free_slot->fd = fd;
        free_slot->app_wd = wd;
        free_slot->sock_wd = sock_wd;
        sock_wd = -1;
    }
    pthread_mutex_unlock(&inotify_mutex);
    if (sock_wd >= 0) {
        real_inotify_rm_watch(fd, sock_wd);
    }
    return wd;
}

int inotify_rm_watch(int fd, int wd) {
    if (load_real_func(&real_inotify_rm_watch, "inotify_rm_watch") < 0) {
        errno = EFAULT;
        return -1;
    }
    int sock_wd = -1;
    pthread_mutex_lock(&inotify_mutex);
    for (int i = 0; i < SJI_MAX_INOTIFY_WATCHES; i++) {
        sji_inotify_watch_t *w = &inotify_watches[i];
        if (w->used && w->fd == fd && w->app_wd == wd) {
            sock_wd = w->sock_wd;
            w->used = 0;
            atomic_fetch_sub_explicit(&inotify_watches_used, 1, memory_order_release);
        }
    }
    pthread_mutex_unlock(&inotify_mutex);
    int ret = real_inotify_rm_watch(fd, wd);
    if (sock_wd >= 0) {
        int saved = errno;
        real_inotify_rm_watch(fd, sock_wd);
        errno = saved;
    }
    return ret;
}

/* A read() on a shadowed inotify fd: the socket directory's records are
 * rewritten to the /dev/input watch and node names, the rest pass through.
 * Records only shrink or vanish, so the rewrite is in place; a read that
 * carried nothing for the application is read again on a blocking fd and
 * answered EAGAIN on a non-blocking one, never 0, which would read as EOF. */
static ssize_t inotify_read(int fd, void *buf, size_t count) {
    for (;;) {
        ssize_t n = real_read(fd, buf, count);
        if (n <= 0) return n;
        sji_inotify_watch_t watches[SJI_MAX_INOTIFY_WATCHES];
        int nwatch = 0;
        pthread_mutex_lock(&inotify_mutex);
        for (int i = 0; i < SJI_MAX_INOTIFY_WATCHES; i++) {
            if (inotify_watches[i].used && inotify_watches[i].fd == fd) watches[nwatch++] = inotify_watches[i];
        }
        pthread_mutex_unlock(&inotify_mutex);
        unsigned char *p = buf;
        size_t in = 0, out = 0, total = (size_t)n;
        while (in + sizeof(struct inotify_event) <= total) {
            struct inotify_event ev;
            memcpy(&ev, p + in, sizeof(ev));
            size_t rec = sizeof(ev) + ev.len;
            if (in + rec > total) break;
            const sji_inotify_watch_t *w = NULL;
            for (int i = 0; i < nwatch; i++) {
                if (watches[i].sock_wd == ev.wd) { w = &watches[i]; break; }
            }
            if (!w) {
                if (out != in) memmove(p + out, p + in, rec);
                out += rec;
                in += rec;
                continue;
            }
            char name[NAME_MAX + 1];
            const char *node = NULL;
            if (ev.len > 0) {
                size_t nl = strnlen((const char *)(p + in + sizeof(ev)), ev.len);
                if (nl <= NAME_MAX) {
                    memcpy(name, p + in + sizeof(ev), nl);
                    name[nl] = '\0';
                    node = ev_node_for_socket_name(name);
                }
            }
            in += rec;
            if (!node) continue;
            size_t node_len = strlen(node) + 1;
            struct inotify_event outev = {
                .wd = w->app_wd,
                .mask = ev.mask,
                .cookie = ev.cookie,
                .len = (uint32_t)((node_len + sizeof(ev) - 1) / sizeof(ev) * sizeof(ev)),
            };
            memcpy(p + out, &outev, sizeof(outev));
            memset(p + out + sizeof(outev), 0, outev.len);
            memcpy(p + out + sizeof(outev), node, node_len);
            out += sizeof(outev) + outev.len;
        }
        if (in < total) {
            memmove(p + out, p + in, total - in);
            out += total - in;
        }
        if (out > 0) return (ssize_t)out;
        int flags = fcntl(fd, F_GETFL);
        if (flags >= 0 && (flags & O_NONBLOCK)) {
            errno = EAGAIN;
            return -1;
        }
    }
}

int close(int fd) {
    if (load_real_func(&real_close, "close") < 0) {
        sji_log_error("CRITICAL: real_close not loaded. Cannot proceed with close call.");
        errno = EFAULT;
        return -1;
    }
    inotify_forget_fd(fd);

    if (udyn_active) {
        pthread_mutex_lock(&udyn_mutex);
        udyn_creator_t *c = udyn_creator_for_fd_locked(fd);
        if (c) {
            udyn_destroy_created(c);
            int peer = c->peer_fd;
            c->token_fd = -1;
            c->peer_fd = -1;
            pthread_mutex_unlock(&udyn_mutex);
            if (peer >= 0) real_close(peer);
            udyn_active--;
            return real_close(fd);
        }
        udyn_consumer_t *co = udyn_consumer_for_fd_locked(fd);
        if (co) {
            co->fd = -1;
            pthread_mutex_unlock(&udyn_mutex);
            udyn_active--;
            return real_close(fd);
        }
        pthread_mutex_unlock(&udyn_mutex);
    }

    if (no_interposed_handles()) {
        return real_close(fd);
    }
    pthread_mutex_lock(&interposers_mutex);
    for (size_t i = 0; i < NUM_INTERPOSERS(); i++) {
        js_interposer_t *interposer = &interposers[i];
        for (int h = 0; h < interposer->handle_count; h++) {
            if (interposer->handles[h].fd != fd) {
                continue;
            }
            /* Retire the handle before calling real_close(): on Linux the fd
             * is released by the kernel even when close() reports an error
             * (e.g. EINTR), so keeping the entry would leave a stale mapping
             * that could hijack a later reused fd number. */
            interposer->handles[h] = interposer->handles[interposer->handle_count - 1];
            interposer->handle_count--;
            atomic_fetch_sub_explicit(&interposed_handles_open, 1, memory_order_release);
            if (interposer->handle_count == 0) {
                memset(&(interposer->js_config), 0, sizeof(js_config_t));
            }
            int ret = real_close(fd);
            int close_errno = errno;
            /* Log after unlock so a blocked stderr can't stall other hooked calls. */
            const char *dev = interposer->open_dev_name;
            int remaining = interposer->handle_count;
            pthread_mutex_unlock(&interposers_mutex);
            if (ret != 0) {
                sji_log_error("real_close on socket fd %d for %s failed: %s. Handle retired anyway.",
                              fd, dev, strerror(close_errno));
            }
            sji_log_info("Intercepted 'close' for interposed fd %d (device %s); %d handle(s) still open.",
                         fd, dev, remaining);
            errno = close_errno;
            return ret;
        }
    }
    pthread_mutex_unlock(&interposers_mutex);
    return real_close(fd);
}

/**
 * Bounded drain of the remainder of a partially consumed event. The peek and
 * the consuming recv() are not atomic, so a non-blocking consume can come up
 * short; those bytes are already out of the kernel buffer, so the rest is
 * drained here, waiting with poll() for at most `budget_ms` so a peer that
 * stalls mid-event cannot hang the caller. Appends at `*consumed`.
 *
 * @return 1 once the whole event is in `buf`; 0 when only a prefix is (budget
 *         exhausted, EOF, or hard error), with `*consumed` counting it.
 */
static int drain_event_remainder(int fd, void *buf, size_t *consumed, size_t event_size, int budget_ms) {
    struct timespec drain_start;
    clock_gettime(CLOCK_MONOTONIC, &drain_start);
    while (*consumed < event_size) {
        ssize_t tail = recv(fd, (char *)buf + *consumed, event_size - *consumed, MSG_DONTWAIT);
        if (tail > 0) {
            *consumed += (size_t)tail;
            continue;
        }
        if (tail == 0) {
            return 0; /* EOF mid-event */
        }
        if (errno != EAGAIN && errno != EWOULDBLOCK) {
            return 0; /* hard error */
        }
        struct timespec drain_now;
        clock_gettime(CLOCK_MONOTONIC, &drain_now);
        long elapsed_ms = (drain_now.tv_sec - drain_start.tv_sec) * 1000L +
                          (drain_now.tv_nsec - drain_start.tv_nsec) / 1000000L;
        int remaining_ms = budget_ms - (int)elapsed_ms;
        if (remaining_ms <= 0) {
            return 0; /* drain budget exhausted */
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int prc = poll(&pfd, 1, remaining_ms);
        if (prc <= 0) {
            return 0; /* timeout (0) or poll error/EINTR (<0) */
        }
    }
    return 1;
}

/**
 * Stashes a partial-event prefix on the handle owning `fd` for its next read().
 * Caller holds interposers_mutex. A lookup miss means the handle was closed
 * concurrently; the bytes are dropped, but that fd is already dead.
 */
static void stash_partial_event_locked(int fd, const void *buf, size_t len) {
    if (len == 0 || len > SJI_MAX_EVENT_SIZE) {
        return;
    }
    int handle_idx = -1;
    js_interposer_t *slot = find_interposer_for_fd_locked(fd, NULL, &handle_idx);
    if (slot != NULL && handle_idx >= 0) {
        memcpy(slot->handles[handle_idx].partial, buf, len);
        slot->handles[handle_idx].partial_len = len;
    }
}

/**
 * Blocking read of the rest of one event from `*consumed`. recv(MSG_WAITALL)
 * alone returns a short count when a signal lands mid-transfer, which handed
 * to the application would desync the SOCK_STREAM, so a short return counts as
 * progress and EINTR restarts; EINTR surfaces only while nothing of the event
 * is held yet. `*consumed` always reflects the bytes in `buf`, so on EOF or a
 * hard error the caller can stash the prefix.
 *
 * @return 1 once the event is complete; 0 on EOF mid-event; -1 with errno set.
 */
static int recv_event_rest_blocking(int fd, void *buf, size_t *consumed, size_t event_size) {
    while (*consumed < event_size) {
        ssize_t tail = recv(fd, (char *)buf + *consumed, event_size - *consumed, MSG_WAITALL);
        if (tail > 0) {
            *consumed += (size_t)tail; /* short == interrupted mid-event: keep going */
            continue;
        }
        if (tail == 0) {
            return 0; /* EOF */
        }
        if (errno == EINTR) {
            if (*consumed == 0) {
                return -1; /* nothing consumed: let the app see EINTR */
            }
            continue;
        }
        return -1;
    }
    return 1;
}

/**
 * Interposed read(): one whole event (js_event or input_event by device type)
 * per call, EINVAL for a buffer smaller than that. The event stream must never
 * be consumed short, or every later read is misaligned: a non-blocking handle
 * peeks before consuming, and a partially drained event (non-blocking budget
 * exhausted, or EOF/error on a blocking handle) is stashed on the handle and
 * completed by its next read(). Blocking mode follows the socket's actual
 * O_NONBLOCK flag, the handle's open() flags being the fallback.
 */
/* Event writes to a created uinput device fan out to its readers, and those to
 * an evdev pad handle carry its force feedback (sji_ev_write); every other
 * write passes straight through, and an app that opened neither pays nothing
 * (udyn_active and the open-handle count stay zero). */
ssize_t write(int fd, const void *buf, size_t count) {
    if (load_real_func(&real_write, "write") < 0) {
        errno = EFAULT;
        return -1;
    }
    if (udyn_active) {
        pthread_mutex_lock(&udyn_mutex);
        udyn_creator_t *c = udyn_creator_for_fd_locked(fd);
        if (c) {
            ssize_t r = udyn_creator_write(c, buf, count);
            pthread_mutex_unlock(&udyn_mutex);
            return r;
        }
        pthread_mutex_unlock(&udyn_mutex);
    }
    if (!no_interposed_handles()) {
        pthread_mutex_lock(&interposers_mutex);
        js_interposer_t *it = find_interposer_for_fd_locked(fd, NULL, NULL);
        int evdev = it != NULL && it->type == DEV_TYPE_EV;
        pthread_mutex_unlock(&interposers_mutex);
        if (evdev) return sji_ev_write(fd, buf, count);
    }
    return real_write(fd, buf, count);
}

ssize_t read(int fd, void *buf, size_t count) {
    if (load_real_func(&real_read, "read") < 0) {
        sji_log_error("CRITICAL: real_read not loaded. Cannot proceed with read call.");
        errno = EFAULT;
        return -1;
    }
    if (inotify_fd_tracked(fd)) {
        return inotify_read(fd, buf, count);
    }

    if (udyn_active) {
        pthread_mutex_lock(&udyn_mutex);
        udyn_consumer_t *co = udyn_consumer_for_fd_locked(fd);
        pthread_mutex_unlock(&udyn_mutex);
        if (co) {
            return udyn_consumer_read(co, buf, count);
        }
    }

    if (no_interposed_handles()) {
        return real_read(fd, buf, count);
    }
    js_interposer_t *interposer = NULL;
    int handle_open_flags = 0;
    /* Taken under the lookup's lock so a concurrent close() can't tear the
     * handle out mid-copy. */
    unsigned char stashed[SJI_MAX_EVENT_SIZE];
    size_t stashed_len = 0;
    int handle_idx = -1;
    pthread_mutex_lock(&interposers_mutex);
    interposer = find_interposer_for_fd_locked(fd, &handle_open_flags, &handle_idx);
    if (interposer != NULL && handle_idx >= 0 && interposer->handles[handle_idx].partial_len > 0) {
        stashed_len = interposer->handles[handle_idx].partial_len;
        memcpy(stashed, interposer->handles[handle_idx].partial, stashed_len);
        interposer->handles[handle_idx].partial_len = 0;
    }
    pthread_mutex_unlock(&interposers_mutex);

    if (interposer == NULL) {
        return real_read(fd, buf, count);
    }

    size_t event_size;
    if (interposer->type == DEV_TYPE_JS) {
        event_size = sizeof(struct js_event);
    } else if (interposer->type == DEV_TYPE_EV) {
        event_size = sizeof(struct input_event);
    } else {
        sji_log_error("read: Unknown interposer type %d for fd %d (%s)", interposer->type, fd, interposer->open_dev_name);
        errno = EBADF;
        return -1;
    }

    if (count == 0) return 0;

    if (count < event_size) {
        sji_log_warn("read for %s (fd %d): app buffer too small (%zu bytes) for one event (%zu bytes).",
                     interposer->open_dev_name, fd, count, event_size);
        errno = EINVAL;
        return -1;
    }

    /* Unlocked from here: a concurrent close() retiring the handle leaves the
     * caller's fd with kernel read() semantics (EBADF at worst). */
    int socket_actual_flags = fcntl(fd, F_GETFL, 0);
    int socket_is_actually_nonblocking = (socket_actual_flags != -1 && (socket_actual_flags & O_NONBLOCK));

    if (socket_actual_flags == -1) {
        sji_log_warn("read: fcntl(F_GETFL) failed for sockfd %d (%s): %s. Proceeding, assuming blocking status based on this handle's open() flags.",
                     fd, interposer->open_dev_name, strerror(errno));
        socket_is_actually_nonblocking = (handle_open_flags & O_NONBLOCK);
    }

    const int drain_budget_ms = 10;

    if (stashed_len > 0) {
        memcpy(buf, stashed, stashed_len);
        size_t event_consumed = stashed_len;
        if (socket_is_actually_nonblocking) {
            if (!drain_event_remainder(fd, buf, &event_consumed, event_size, drain_budget_ms)) {
                /* Still short: re-stash and have the caller retry; no bytes lost. */
                pthread_mutex_lock(&interposers_mutex);
                stash_partial_event_locked(fd, buf, event_consumed);
                pthread_mutex_unlock(&interposers_mutex);
                errno = EAGAIN;
                return -1;
            }
        } else {
            int rest = recv_event_rest_blocking(fd, buf, &event_consumed, event_size);
            if (rest != 1) {
                /* Re-stash the prefix, then surface the EOF/error. */
                if (rest == 0) {
                    sji_log_info("SOCKET_READ_EOF: fd %d (%s) closed mid-stashed-event.",
                                 fd, interposer->open_dev_name);
                } else {
                    sji_log_error("SOCKET_READ_ERR: fd %d (%s) failed completing stashed event: %s",
                                  fd, interposer->open_dev_name, strerror(errno));
                }
                int saved_errno = errno;
                pthread_mutex_lock(&interposers_mutex);
                stash_partial_event_locked(fd, buf, event_consumed);
                pthread_mutex_unlock(&interposers_mutex);
                errno = saved_errno;
                return rest; /* 0 (EOF) or -1 (error) */
            }
        }
        sji_log_debug("SOCKET_READ_OK: completed stashed event (%zu bytes) on fd %d (%s)",
                      event_consumed, fd, interposer->open_dev_name);
        return (ssize_t)event_consumed;
    }

    ssize_t bytes_read;
    if (socket_is_actually_nonblocking) {
        /* Peek first; only dequeue once a whole event is buffered. */
        ssize_t peeked = recv(fd, buf, event_size, MSG_PEEK | MSG_DONTWAIT);
        if (peeked > 0 && (size_t)peeked < event_size) {
            sji_log_debug("read: sockfd %d (%s) has a partial event buffered (%zd/%zu bytes); leaving it queued.",
                          fd, interposer->open_dev_name, peeked, event_size);
            errno = EAGAIN;
            return -1;
        }
        if (peeked <= 0) {
            bytes_read = peeked; /* error (e.g. EAGAIN) or EOF; handled below */
        } else {
            /* Peek and consume aren't atomic: a short consume must be drained. */
            bytes_read = recv(fd, buf, event_size, MSG_DONTWAIT);
            if (bytes_read > 0 && (size_t)bytes_read < event_size) {
                size_t event_consumed = (size_t)bytes_read;
                if (!drain_event_remainder(fd, buf, &event_consumed, event_size, drain_budget_ms)) {
                    /* Stash the prefix and report EAGAIN; the next read completes it. */
                    pthread_mutex_lock(&interposers_mutex);
                    stash_partial_event_locked(fd, buf, event_consumed);
                    pthread_mutex_unlock(&interposers_mutex);
                    sji_log_debug("read: sockfd %d (%s) drained only %zu/%zu bytes; stashed and returning EAGAIN.",
                                  fd, interposer->open_dev_name, event_consumed, event_size);
                    errno = EAGAIN;
                    return -1;
                }
                bytes_read = (ssize_t)event_consumed;
            }
        }
    } else {
        size_t event_consumed = 0;
        int rest = recv_event_rest_blocking(fd, buf, &event_consumed, event_size);
        if (rest == 1) {
            bytes_read = (ssize_t)event_consumed;
        } else {
            if (event_consumed > 0) {
                /* Keep the prefix for the next read rather than return it short. */
                int saved_errno = errno;
                pthread_mutex_lock(&interposers_mutex);
                stash_partial_event_locked(fd, buf, event_consumed);
                pthread_mutex_unlock(&interposers_mutex);
                errno = saved_errno;
            }
            bytes_read = rest; /* 0 (EOF) or -1 (error) */
        }
    }

    if (bytes_read == -1) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (socket_is_actually_nonblocking) {
                 sji_log_debug("read: sockfd %d (%s) non-blocking, no data (EAGAIN/EWOULDBLOCK)", fd, interposer->open_dev_name);
            } else {
                 sji_log_warn("read: sockfd %d (%s) reported as blocking, but got EAGAIN/EWOULDBLOCK. This might indicate an issue or a race condition.", fd, interposer->open_dev_name);
            }
        } else {
            sji_log_error("SOCKET_READ_ERR: read from socket_fd %d (%s) failed: %s (errno %d)",
                          fd, interposer->open_dev_name, strerror(errno), errno);
        }
        return -1;
    } else if (bytes_read == 0) {
        sji_log_info("SOCKET_READ_EOF: read from socket_fd %d (%s) returned 0 (EOF - server closed connection?)",
                     fd, interposer->open_dev_name);
        return 0;
    } else {
        sji_log_debug("SOCKET_READ_OK: read %zd bytes from socket_fd %d (%s)",
                     bytes_read, fd, interposer->open_dev_name);
        if (bytes_read > 0 && (size_t)bytes_read < event_size) {
            sji_log_warn("SOCKET_READ_PARTIAL: read %zd bytes from socket_fd %d (%s), but expected %zu. This might cause issues.",
                         bytes_read, fd, interposer->open_dev_name, event_size);
        }
    }
    return bytes_read;
}

#ifdef __GLIBC__
/* The fortified read() (a destination whose size the compiler knows but a
 * count it cannot prove fits): the real entry point keeps its overflow abort
 * for every fd, then an interposed handle, a created device's reader, or a
 * shadowed inotify fd is served by read() above. */
ssize_t __read_chk(int fd, void *buf, size_t nbytes, size_t buflen) {
    if (load_real_func(&real___read_chk, "__read_chk") < 0) {
        errno = EFAULT;
        return -1;
    }
    if (nbytes > buflen) {
        return real___read_chk(fd, buf, nbytes, buflen);
    }
    int interposed = inotify_fd_tracked(fd);
    if (!interposed && udyn_active) {
        pthread_mutex_lock(&udyn_mutex);
        interposed = udyn_consumer_for_fd_locked(fd) != NULL;
        pthread_mutex_unlock(&udyn_mutex);
    }
    if (!interposed && !no_interposed_handles()) {
        pthread_mutex_lock(&interposers_mutex);
        interposed = find_interposer_for_fd_locked(fd, NULL, NULL) != NULL;
        pthread_mutex_unlock(&interposers_mutex);
    }
    return interposed ? read(fd, buf, nbytes) : real___read_chk(fd, buf, nbytes, buflen);
}
#endif

/* An interposed handle added to or modified in an epoll set is switched to
 * O_NONBLOCK first, as epoll consumers expect; only that handle's connection
 * is affected. */
int epoll_ctl(int epfd, int op, int fd, struct epoll_event *event) {
    if (load_real_func(&real_epoll_ctl, "epoll_ctl") < 0) {
        sji_log_error("CRITICAL: real_epoll_ctl not loaded. Cannot proceed with epoll_ctl call.");
        errno = EFAULT;
        return -1;
    }

    if ((op == EPOLL_CTL_ADD || op == EPOLL_CTL_MOD) && !no_interposed_handles()) {
        pthread_mutex_lock(&interposers_mutex);
        js_interposer_t *interposer = find_interposer_for_fd_locked(fd, NULL, NULL);
        const char *dev = NULL;
        int nb_ret = 0;
        if (interposer != NULL) {
            /* Log after unlock so a blocked stderr can't stall other hooked calls. */
            dev = interposer->open_dev_name;
            nb_ret = make_socket_nonblocking(fd);
        }
        pthread_mutex_unlock(&interposers_mutex);
        if (dev != NULL) {
            sji_log_info("epoll_ctl %s for interposed socket fd %d (%s). Ensuring O_NONBLOCK.",
                         (op == EPOLL_CTL_ADD ? "ADD" : "MOD"), fd, dev);
            if (nb_ret == -1) {
                sji_log_warn("epoll_ctl: Failed to ensure O_NONBLOCK for socket fd %d (%s). Epoll behavior might be affected.",
                             fd, dev);
            }
        }
    }
    return real_epoll_ctl(epfd, op, fd, event);
}

/**
 * joydev (JSIOC*) ioctls for a js node, answered from the server config and
 * the hard-coded identity; the map setters are refused with EPERM (the maps
 * come from the server) and anything else is ENOTTY. `interposer` is the
 * dispatcher's snapshot; JSIOCSCORR writes its corr, which ioctl() persists.
 *
 * @return 0, the string length for JSIOCGNAME, or -1 with errno set.
 */
int intercept_js_ioctl(js_interposer_t *interposer, int fd, ioctl_request_t request, void *arg) {
    int len;
    uint8_t *u8_ptr;
    uint16_t *u16_ptr;
    int ret_val = 0;
    (void)fd; /* signature symmetry with the EV handler */
    errno = 0;

    if (_IOC_TYPE(request) != 'j') {
        sji_log_warn("IOCTL_JS(%s): Received non-joystick ioctl 0x%lx (Type '%c', NR 0x%02x) on JS device. Setting ENOTTY.",
                       interposer->open_dev_name, (unsigned long)request, _IOC_TYPE(request), _IOC_NR(request));
        errno = ENOTTY;
        ret_val = -1;
        goto exit_js_ioctl;
    }

    switch (_IOC_NR(request)) {
    case 0x01: /* JSIOCGVERSION */
        if (!arg) { errno = EFAULT; ret_val = -1; break; }
        *((uint32_t *)arg) = JS_VERSION;
        sji_log_info("IOCTL_JS(%s): JSIOCGVERSION -> 0x%08x", interposer->open_dev_name, JS_VERSION);
        break;
    case 0x11: /* JSIOCGAXES */
        if (!arg) { errno = EFAULT; ret_val = -1; break; }
        *((uint8_t *)arg) = interposer->js_config.num_axes;
        sji_log_info("IOCTL_JS(%s): JSIOCGAXES -> %u (from server config)", interposer->open_dev_name, interposer->js_config.num_axes);
        break;
    case 0x12: /* JSIOCGBUTTONS */
        if (!arg) { errno = EFAULT; ret_val = -1; break; }
        *((uint8_t *)arg) = interposer->js_config.num_btns;
        sji_log_info("IOCTL_JS(%s): JSIOCGBUTTONS -> %u (from server config)", interposer->open_dev_name, interposer->js_config.num_btns);
        break;
    case 0x13: /* JSIOCGNAME(len) */
        len = _IOC_SIZE(request);
        if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; break; }
        strncpy((char *)arg, FAKE_UDEV_DEVICE_NAME, len -1 );
        ((char *)arg)[len - 1] = '\0';
        sji_log_info("IOCTL_JS(%s): JSIOCGNAME(%d) -> '%s' (Hardcoded for fake_udev sync)",
                     interposer->open_dev_name, len, FAKE_UDEV_DEVICE_NAME);
        ret_val = strlen((char*)arg);
        break;
    case 0x21: /* JSIOCSCORR */
        if (!arg || _IOC_SIZE(request) != sizeof(js_corr_t)) { errno = EINVAL; ret_val = -1; break; }
        memcpy(&interposer->corr, arg, sizeof(js_corr_t));
        sji_log_info("IOCTL_JS(%s): JSIOCSCORR (noop, correction data stored)", interposer->open_dev_name);
        break;
    case 0x22: /* JSIOCGCORR */
        if (!arg || _IOC_SIZE(request) != sizeof(js_corr_t)) { errno = EINVAL; ret_val = -1; break; }
        memcpy(arg, &interposer->corr, sizeof(js_corr_t));
        sji_log_info("IOCTL_JS(%s): JSIOCGCORR (returned stored data)", interposer->open_dev_name);
        break;
    case 0x31: /* JSIOCSAXMAP */
        sji_log_warn("IOCTL_JS(%s): JSIOCSAXMAP (not supported, config from socket). Setting EPERM.", interposer->open_dev_name);
        errno = EPERM; ret_val = -1; break;
    case 0x32: /* JSIOCGAXMAP */
        if (!arg) { errno = EFAULT; ret_val = -1; break; }
        u8_ptr = (uint8_t *)arg;
        if (_IOC_SIZE(request) < interposer->js_config.num_axes * sizeof(uint8_t) ||
            interposer->js_config.num_axes > INTERPOSER_MAX_AXES) {
            sji_log_error("IOCTL_JS(%s): JSIOCGAXMAP invalid size/count. ReqSize: %u, CfgAxes: %u. Setting EINVAL.",
                          interposer->open_dev_name, _IOC_SIZE(request), interposer->js_config.num_axes);
            errno = EINVAL; ret_val = -1; break;
        }
        memcpy(u8_ptr, interposer->js_config.axes_map, interposer->js_config.num_axes * sizeof(uint8_t));
        sji_log_info("IOCTL_JS(%s): JSIOCGAXMAP (%u axes from server config)", interposer->open_dev_name, interposer->js_config.num_axes);
        break;
    case 0x33: /* JSIOCSBTNMAP */
        sji_log_warn("IOCTL_JS(%s): JSIOCSBTNMAP (not supported, config from socket). Setting EPERM.", interposer->open_dev_name);
        errno = EPERM; ret_val = -1; break;
    case 0x34: /* JSIOCGBTNMAP */
        if (!arg) { errno = EFAULT; ret_val = -1; break; }
        u16_ptr = (uint16_t *)arg;
        if (_IOC_SIZE(request) < interposer->js_config.num_btns * sizeof(uint16_t) ||
            interposer->js_config.num_btns > INTERPOSER_MAX_BTNS) {
            sji_log_error("IOCTL_JS(%s): JSIOCGBTNMAP invalid size/count. ReqSize: %u, CfgBtns: %u. Setting EINVAL.",
                          interposer->open_dev_name, _IOC_SIZE(request), interposer->js_config.num_btns);
            errno = EINVAL; ret_val = -1; break;
        }
        memcpy(u16_ptr, interposer->js_config.btn_map, interposer->js_config.num_btns * sizeof(uint16_t));
        sji_log_info("IOCTL_JS(%s): JSIOCGBTNMAP (%u buttons from server config)", interposer->open_dev_name, interposer->js_config.num_btns);
        break;
    default:
        sji_log_warn("IOCTL_JS(%s): Unhandled joystick ioctl request 0x%lx (NR=0x%02x). Setting ENOTTY.",
                     interposer->open_dev_name, (unsigned long)request, _IOC_NR(request));
        errno = ENOTTY;
        ret_val = -1;
        break;
    }

exit_js_ioctl:
    if (ret_val < 0 && errno == 0) {
        errno = ENOTTY;
    } else if (ret_val >= 0) {
        errno = 0;
    }
    sji_log_debug("IOCTL_JS_RETURN(%s): req=0x%lx, ret_val=%d, errno=%d (%s)",
                 interposer->open_dev_name, (unsigned long)request, ret_val, errno, (errno != 0 ? strerror(errno) : "Success"));
    return ret_val;
}

/**
 * evdev (EVIOC*) ioctls for an event node: identity from the FAKE_UDEV_*
 * values, key and abs capability bits from the server config, fixed absinfo
 * ranges, no input properties, and the force feedback of a memless pad,
 * whose effects the handle keeps (sji_ff_upload). `array_idx` is the slot's
 * index in interposers[], from which the pad number for
 * EVIOCGPHYS/EVIOCGUNIQ derives. Anything else, including joydev ioctls, is
 * ENOTTY.
 *
 * @return 0, a string length, or the buffer length, or -1 with errno set.
 */
int intercept_ev_ioctl(js_interposer_t *interposer, ptrdiff_t array_idx, int fd, ioctl_request_t request, void *arg) {
    struct input_absinfo *absinfo_ptr;
    struct input_id *id_ptr;
    struct ff_effect *effect_s_ptr;
    int effect_id_val;
    int ev_version = 0x010001;
    int len;
    unsigned int i;
    int ret_val = 0;
    errno = 0;
    (void)fd; /* signature symmetry with the JS handler */

    char ioctl_type = _IOC_TYPE(request);
    unsigned int ioctl_nr = _IOC_NR(request);
    unsigned int ioctl_size = _IOC_SIZE(request);

    if (ioctl_type == 'E') {

        if (ioctl_nr >= _IOC_NR(EVIOCGABS(0)) && ioctl_nr < (_IOC_NR(EVIOCGABS(0)) + ABS_CNT)) {
            uint8_t abs_code = ioctl_nr - _IOC_NR(EVIOCGABS(0));
            if (!arg || ioctl_size < sizeof(struct input_absinfo)) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            absinfo_ptr = (struct input_absinfo *)arg;
            memset(absinfo_ptr, 0, sizeof(struct input_absinfo));

            absinfo_ptr->value = 0;
            absinfo_ptr->minimum = ABS_AXIS_MIN_DEFAULT;
            absinfo_ptr->maximum = ABS_AXIS_MAX_DEFAULT;
            absinfo_ptr->fuzz = 16;
            absinfo_ptr->flat = 128;
            absinfo_ptr->resolution = 1;

            if (abs_code == ABS_X || abs_code == ABS_Y || abs_code == ABS_RX || abs_code == ABS_RY || abs_code == ABS_Z || abs_code == ABS_RZ) {
                absinfo_ptr->minimum = ABS_AXIS_MIN_DEFAULT; 
                absinfo_ptr->maximum = ABS_AXIS_MAX_DEFAULT; 
                absinfo_ptr->fuzz = 16;     
                absinfo_ptr->flat = 128;    
                absinfo_ptr->resolution = 1;
                sji_log_debug("IOCTL_EV(%s): EVIOCGABS(0x%02x) - Main analog stick. min=%d, max=%d, res=%d",
                             interposer->open_dev_name, abs_code, absinfo_ptr->minimum, absinfo_ptr->maximum, absinfo_ptr->resolution);
            } else if (abs_code == ABS_HAT0X || abs_code == ABS_HAT0Y) {
                absinfo_ptr->minimum = ABS_HAT_MIN_DEFAULT;
                absinfo_ptr->maximum = ABS_HAT_MAX_DEFAULT;
                absinfo_ptr->fuzz = 0;
                absinfo_ptr->flat = 0;
                absinfo_ptr->resolution = 0;
                sji_log_debug("IOCTL_EV(%s): EVIOCGABS(0x%02x) - HAT/D-pad axis. min=%d, max=%d, res=%d",
                             interposer->open_dev_name, abs_code, absinfo_ptr->minimum, absinfo_ptr->maximum, absinfo_ptr->resolution);
            } else {
                 sji_log_debug("IOCTL_EV(%s): EVIOCGABS(0x%02x) - Other axis. Using general defaults. min=%d, max=%d, res=%d",
                             interposer->open_dev_name, abs_code, absinfo_ptr->minimum, absinfo_ptr->maximum, absinfo_ptr->resolution);
            }
         
            sji_log_info("IOCTL_EV(%s): EVIOCGABS(0x%02x) -> value=%d, min=%d, max=%d, fuzz=%d, flat=%d, res=%d",
                         interposer->open_dev_name, abs_code,
                         absinfo_ptr->value, absinfo_ptr->minimum, absinfo_ptr->maximum,
                         absinfo_ptr->fuzz, absinfo_ptr->flat, absinfo_ptr->resolution); 
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGNAME(0))) {
            len = ioctl_size;
            if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            strncpy((char *)arg, FAKE_UDEV_DEVICE_NAME, len - 1);
            ((char *)arg)[len - 1] = '\0';
            sji_log_info("IOCTL_EV(%s): EVIOCGNAME(%d) -> '%s' (Hardcoded for fake_udev sync)",
                         interposer->open_dev_name, len, (char *)arg);
            ret_val = strlen((char *)arg);
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGPHYS(0))) {
            len = ioctl_size; 
            if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }

            ptrdiff_t interposer_array_idx = array_idx;
            int gamepad_idx = -1;

            if (interposer_array_idx >= 0 && (size_t)interposer_array_idx < NUM_INTERPOSERS() && interposer->type == DEV_TYPE_EV) {
                gamepad_idx = interposer_array_idx - NUM_JS_INTERPOSERS;
            }
            
            if (gamepad_idx < 0) { 
                sji_log_error("IOCTL_EV(%s): EVIOCGPHYS - Could not determine valid gamepad index (%td, type %d). Setting EINVAL.", 
                              interposer->open_dev_name, interposer_array_idx, interposer->type);
                errno = EINVAL; ret_val = -1; goto exit_ev_ioctl;
            }
            
            snprintf((char *)arg, len, "virtual/input/selkies_ev%d/phys", gamepad_idx);
            ret_val = strlen((char *)arg); 
            
            sji_log_info("IOCTL_EV(%s): EVIOCGPHYS(%d) -> '%s'",
                         interposer->open_dev_name, len, (char *)arg);
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGUNIQ(0))) {
            len = ioctl_size;
            if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }

            ptrdiff_t interposer_array_idx = array_idx;
            int gamepad_idx = -1;

            if (interposer_array_idx >= NUM_JS_INTERPOSERS && (size_t)interposer_array_idx < NUM_INTERPOSERS() && interposer->type == DEV_TYPE_EV) {
                gamepad_idx = interposer_array_idx - NUM_JS_INTERPOSERS;
            }

            if (gamepad_idx != -1) {
                /* Must match the "uniq" sysattr fake-udev publishes for the pad. */
                snprintf((char *)arg, len, "SGVP%04d", gamepad_idx);
            } else {
                sji_log_warn("IOCTL_EV(%s): EVIOCGUNIQ - Could not determine valid gamepad index for unique ID. Using fallback.", interposer->open_dev_name);
                strncpy((char *)arg, "SGVP-UNKNOWN", len -1);
            }
            ((char *)arg)[len - 1] = '\0'; 
            ret_val = strlen((char *)arg); 

            sji_log_info("IOCTL_EV(%s): EVIOCGUNIQ(%d) -> '%s'",
                         interposer->open_dev_name, len, (char *)arg);
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGPROP(0))) {
            len = ioctl_size;
            if (!arg || len <=0 ) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            /* No properties, like a real Xbox 360 pad: any bit here (e.g.
             * INPUT_PROP_POINTING_STICK) makes udev/libinput input_id classify
             * the device as a pointer and SDL2-evdev apps (Xemu) lose the pad. */
            memset(arg, 0, len);
            ret_val = (int)len;
            sji_log_info("IOCTL_EV(%s): EVIOCGPROP(%d) -> no properties (gamepad)", interposer->open_dev_name, len);
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGKEY(0))) {
            len = ioctl_size;
            if (!arg || len <=0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            memset(arg, 0, len);
            sji_log_info("IOCTL_EV(%s): EVIOCGKEY(%d) (all keys reported up)", interposer->open_dev_name, len);
            ret_val = len;
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGLED(0))) {
            len = ioctl_size;
            if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            
            memset(arg, 0, len); 
            
            sji_log_info("IOCTL_EV(%s): EVIOCGLED(%d) (all LEDs reported off)",
                         interposer->open_dev_name, len);
            ret_val = len;
            goto exit_ev_ioctl;
        }

        if (ioctl_nr == _IOC_NR(EVIOCGSW(0))) {
            len = ioctl_size;
            if (!arg || len <= 0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }

            memset(arg, 0, len);

            sji_log_info("IOCTL_EV(%s): EVIOCGSW(%d) (all switches reported off)",
                         interposer->open_dev_name, len);
            ret_val = len;
            goto exit_ev_ioctl;
        }

        if (ioctl_nr >= _IOC_NR(EVIOCGBIT(0,0)) && ioctl_nr < _IOC_NR(EVIOCGBIT(EV_MAX,0))) {
            unsigned char ev_type_query = ioctl_nr - _IOC_NR(EVIOCGBIT(0,0));
            len = ioctl_size;
            if (!arg || len <=0) { errno = EFAULT; ret_val = -1; goto exit_ev_ioctl; }
            memset(arg, 0, len);

            if (ev_type_query == 0) {
                if (EV_SYN / 8 < len) ((unsigned char *)arg)[EV_SYN / 8] |= (1 << (EV_SYN % 8));
                if (EV_KEY / 8 < len) ((unsigned char *)arg)[EV_KEY / 8] |= (1 << (EV_KEY % 8));
                if (EV_ABS / 8 < len) ((unsigned char *)arg)[EV_ABS / 8] |= (1 << (EV_ABS % 8));
                if (EV_FF  / 8 < len) ((unsigned char *)arg)[EV_FF  / 8] |= (1 << (EV_FF  % 8));
                sji_log_info("IOCTL_EV(%s): EVIOCGBIT(type 0x00 - General Caps, len %d) -> EV_SYN, EV_KEY, EV_ABS, EV_FF",
                             interposer->open_dev_name, len);
            } else if (ev_type_query == EV_KEY) {
                sji_log_info("IOCTL_EV(%s): EVIOCGBIT(type 0x%02x - EV_KEY, len %d, num_btns_cfg %u from server) - Argument buffer at %p",
                             interposer->open_dev_name, ev_type_query, len, interposer->js_config.num_btns, arg);
                for (i = 0; i < interposer->js_config.num_btns; ++i) {
                    int key_code = interposer->js_config.btn_map[i]; 
                    if (key_code >= 0 && key_code < KEY_MAX && (key_code / 8 < len)) {
                        ((unsigned char *)arg)[key_code / 8] |= (1 << (key_code % 8));
                        sji_log_debug("IOCTL_EV(%s): EVIOCGBIT(EV_KEY) - Setting bit for key_code 0x%03x (Byte %d, Bit %d)", 
                                     interposer->open_dev_name, key_code, key_code / 8, key_code % 8);
                    } else {
                         sji_log_warn("IOCTL_EV(%s): EVIOCGBIT(EV_KEY) - Skipped invalid/OOB key_code 0x%03x from server config (idx %u).", 
                                      interposer->open_dev_name, key_code, i);
                    }
                }
                if (len > 0 && arg) {
                    char bitmask_preview[128] = {0};
                    int preview_len = (len < 16) ? len : 16;
                    for (int k=0; k < preview_len; ++k) {
                        snprintf(bitmask_preview + strlen(bitmask_preview), sizeof(bitmask_preview) - strlen(bitmask_preview), "%02x ", ((unsigned char*)arg)[k]);
                    }
                    sji_log_debug("IOCTL_EV(%s): EVIOCGBIT(EV_KEY) - Returning bitmask (first %d bytes): %s", 
                                 interposer->open_dev_name, preview_len, bitmask_preview);
                }
                ret_val = len; 
                goto exit_ev_ioctl;

            } else if (ev_type_query == EV_ABS) {
                 sji_log_info("IOCTL_EV(%s): EVIOCGBIT(type 0x%02x - EV_ABS, len %d, num_axes_cfg %u from server) - Argument buffer at %p",
                             interposer->open_dev_name, ev_type_query, len, interposer->js_config.num_axes, arg);
                for (i = 0; i < interposer->js_config.num_axes; ++i) {
                    int abs_code = interposer->js_config.axes_map[i]; 
                     if (abs_code >= 0 && abs_code < ABS_MAX && (abs_code / 8 < len)) {
                        ((unsigned char *)arg)[abs_code / 8] |= (1 << (abs_code % 8));
                        sji_log_debug("IOCTL_EV(%s): EVIOCGBIT(EV_ABS) - Setting bit for abs_code 0x%02x (Byte %d, Bit %d)", 
                                     interposer->open_dev_name, abs_code, abs_code / 8, abs_code % 8);
                     } else {
                        sji_log_warn("IOCTL_EV(%s): EVIOCGBIT(EV_ABS) - Skipped invalid/OOB abs_code 0x%02x from server config (idx %u).", 
                                     interposer->open_dev_name, abs_code, i);
                     }
                }
                if (len > 0 && arg) {
                    char bitmask_preview[128] = {0};
                    int preview_len = (len < 16) ? len : 16;
                    for (int k=0; k < preview_len; ++k) {
                        snprintf(bitmask_preview + strlen(bitmask_preview), sizeof(bitmask_preview) - strlen(bitmask_preview), "%02x ", ((unsigned char*)arg)[k]);
                    }
                    sji_log_debug("IOCTL_EV(%s): EVIOCGBIT(EV_ABS) - Returning bitmask (first %d bytes): %s", 
                                 interposer->open_dev_name, preview_len, bitmask_preview);
                }
                ret_val = len;
                goto exit_ev_ioctl;
            } else if (ev_type_query == EV_FF) {
                /* What a memless pad (xpad) reports: rumble, the periodic
                 * waveforms it plays as rumble, and gain. */
                static const int ff_bits[] = { FF_RUMBLE, FF_PERIODIC, FF_SQUARE, FF_TRIANGLE, FF_SINE, FF_GAIN };
                for (i = 0; i < sizeof(ff_bits) / sizeof(ff_bits[0]); i++) {
                    if (ff_bits[i] / 8 < len) ((unsigned char *)arg)[ff_bits[i] / 8] |= (1 << (ff_bits[i] % 8));
                }
                sji_log_info("IOCTL_EV(%s): EVIOCGBIT(type 0x%02x - EV_FF, len %d) -> rumble, periodic, gain",
                interposer->open_dev_name, ev_type_query, len);
                ret_val = len;
                goto exit_ev_ioctl;
            } else {
                sji_log_info("IOCTL_EV(%s): EVIOCGBIT(type 0x%02x - Other, len %d) -> No bits set",
                             interposer->open_dev_name, ev_type_query, len);
            }
            ret_val = len;
            goto exit_ev_ioctl;
        }

        switch (request) {
            case EVIOCGVERSION:
                if (!arg || ioctl_size < sizeof(int)) { errno = EFAULT; ret_val = -1; break; }
                *((int *)arg) = ev_version;
                sji_log_info("IOCTL_EV(%s): EVIOCGVERSION -> 0x%08x", interposer->open_dev_name, ev_version);
                break;
            case EVIOCGID: 
                if (!arg || ioctl_size < sizeof(struct input_id)) { errno = EFAULT; ret_val = -1; break; }
                id_ptr = (struct input_id *)arg;
                memset(id_ptr, 0, sizeof(struct input_id));
                id_ptr->bustype = FAKE_UDEV_BUS_TYPE;
                id_ptr->vendor  = FAKE_UDEV_VENDOR_ID;
                id_ptr->product = FAKE_UDEV_PRODUCT_ID;
                id_ptr->version = FAKE_UDEV_VERSION_ID;
                sji_log_info("IOCTL_EV(%s): EVIOCGID -> bus:0x%04x, ven:0x%04x, prod:0x%04x, ver:0x%04x (Hardcoded for fake_udev sync)",
                               interposer->open_dev_name, id_ptr->bustype, id_ptr->vendor, id_ptr->product, id_ptr->version);
                break;
            case EVIOCGRAB:
                sji_log_info("IOCTL_EV(%s): EVIOCGRAB (noop, success reported)", interposer->open_dev_name);
                break;
            case EVIOCSFF:
                if (!arg || ioctl_size < sizeof(struct ff_effect)) { errno = EFAULT; ret_val = -1; break; }
                effect_s_ptr = (struct ff_effect *)arg;
                ret_val = sji_ff_upload(fd, effect_s_ptr);
                sji_log_info("IOCTL_EV(%s): EVIOCSFF (type: 0x%x) -> id %d, %d",
                               interposer->open_dev_name, effect_s_ptr->type, effect_s_ptr->id, ret_val);
                break;
            case EVIOCRMFF:
                effect_id_val = (int)(intptr_t)arg;
                ret_val = sji_ff_erase(fd, effect_id_val);
                sji_log_info("IOCTL_EV(%s): EVIOCRMFF (id: %d) -> %d", interposer->open_dev_name, effect_id_val, ret_val);
                break;
            case EVIOCGEFFECTS:
                if (!arg || ioctl_size < sizeof(int)) { errno = EFAULT; ret_val = -1; break; }
                *(int *)arg = SJI_FF_EFFECTS;
                sji_log_info("IOCTL_EV(%s): EVIOCGEFFECTS -> %d", interposer->open_dev_name, *(int *)arg);
                break;
            default:
                sji_log_warn("IOCTL_EV(%s): Unhandled EVDEV ioctl request 0x%lx (Type 'E', NR 0x%02x, Size %u). Setting ENOTTY.",
                               interposer->open_dev_name, (unsigned long)request, ioctl_nr, ioctl_size);
                errno = ENOTTY;
                ret_val = -1;
                break;
        }
    } else if (ioctl_type == 'j') {
        /* A kernel evdev node rejects joydev ioctls with ENOTTY, and SDL relies
         * on that to tell it apart from /dev/input/jsX and pick the VID/PID GUID. */
        sji_log_info("IOCTL_EV(%s): Joystick ioctl 0x%lx (Type 'j', NR 0x%02x) on EVDEV device. Reporting ENOTTY (kernel-faithful).",
                       interposer->open_dev_name, (unsigned long)request, ioctl_nr);
        errno = ENOTTY;
        ret_val = -1;
    } else {
        sji_log_warn("IOCTL_EV(%s): Received ioctl with unexpected type '%c' (request 0x%lx, NR 0x%02x). Setting ENOTTY.",
                       interposer->open_dev_name, ioctl_type, (unsigned long)request, ioctl_nr);
        errno = ENOTTY;
        ret_val = -1;
    }

exit_ev_ioctl:
    if (ret_val < 0 && errno == 0) {
        errno = ENOTTY;
    } else if (ret_val >= 0) {
        errno = 0;
    }
    sji_log_debug("IOCTL_EV_RETURN(%s): req=0x%lx, ret_val=%d, errno=%d (%s)",
                 interposer->open_dev_name, (unsigned long)request, ret_val, errno, (errno != 0 ? strerror(errno) : "Success"));
    return ret_val;
}

/**
 * Interposed ioctl(): routes an interposed fd to the js or ev handler on a
 * snapshot of its slot taken under the lock, so the handler (and its logging)
 * runs unlocked. The one handler write, JSIOCSCORR's corr, is persisted back
 * under the lock only if the fd still owns the same slot: between unlock and
 * re-lock the fd may have been closed and reused for another device's handle,
 * and a same-slot match is still correct because corr is device-global.
 */
int ioctl(int fd, ioctl_request_t request, ...) {
    if (load_real_func(&real_ioctl, "ioctl") < 0) {
        sji_log_error("CRITICAL: real_ioctl not loaded. Cannot proceed with ioctl call.");
        errno = EFAULT;
        return -1;
    }

    va_list args_list;
    va_start(args_list, request);
    void *arg_ptr = va_arg(args_list, void *);
    va_end(args_list);

    if (udyn_active) {
        pthread_mutex_lock(&udyn_mutex);
        udyn_creator_t *c = udyn_creator_for_fd_locked(fd);
        if (c) {
            errno = 0;
            int r = udyn_creator_ioctl(c, request, arg_ptr);
            pthread_mutex_unlock(&udyn_mutex);
            return r;
        }
        udyn_consumer_t *co = udyn_consumer_for_fd_locked(fd);
        pthread_mutex_unlock(&udyn_mutex);
        if (co) {
            errno = 0;
            return udyn_consumer_ioctl(co, request, arg_ptr);
        }
    }

    if (no_interposed_handles()) {
        return real_ioctl(fd, request, arg_ptr);
    }
    js_interposer_t *interposer = NULL;
    pthread_mutex_lock(&interposers_mutex);
    interposer = find_interposer_for_fd_locked(fd, NULL, NULL);

    if (interposer == NULL) {
        pthread_mutex_unlock(&interposers_mutex);
        return real_ioctl(fd, request, arg_ptr);
    }

    js_interposer_t snapshot;
    memset(&snapshot, 0, sizeof(snapshot));
    snapshot.type = interposer->type;
    memcpy(snapshot.open_dev_name, interposer->open_dev_name, sizeof(snapshot.open_dev_name));
    snapshot.corr = interposer->corr;
    snapshot.js_config = interposer->js_config;
    ptrdiff_t array_idx = interposer - interposers;
    pthread_mutex_unlock(&interposers_mutex);

    int ioctl_ret;
    errno = 0;
    if (snapshot.type == DEV_TYPE_JS) {
        ioctl_ret = intercept_js_ioctl(&snapshot, fd, request, arg_ptr);
    } else if (snapshot.type == DEV_TYPE_EV) {
        ioctl_ret = intercept_ev_ioctl(&snapshot, array_idx, fd, request, arg_ptr);
    } else {
        sji_log_error("IOCTL(%s): Interposer has unknown type %d for fd %d. This should not happen. Setting EINVAL.",
                       snapshot.open_dev_name, snapshot.type, fd);
        errno = EINVAL;
        return -1;
    }

    if (ioctl_ret >= 0 && _IOC_TYPE(request) == 'j' && _IOC_NR(request) == 0x21) {
        int saved_errno = errno; /* the lookup must not perturb the handler's errno */
        pthread_mutex_lock(&interposers_mutex);
        js_interposer_t *live = find_interposer_for_fd_locked(fd, NULL, NULL);
        if (live != NULL && (live - interposers) == array_idx) {
            live->corr = snapshot.corr;
        } else {
            sji_log_warn("IOCTL(%s): skipping JSIOCSCORR persist-back; fd %d no longer owns the original slot (reuse race).",
                         snapshot.open_dev_name, fd);
        }
        pthread_mutex_unlock(&interposers_mutex);
        errno = saved_errno;
    }
    return ioctl_ret;
}
