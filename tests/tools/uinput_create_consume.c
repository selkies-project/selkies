/* Exercises the interposer's app-created uinput path with no kernel node: one
   process opens /dev/uinput and builds a device, a second opens the resulting
   /dev/input/eventN and checks that it is a character device to stat, lstat and
   fstat, its identity (EVIOCG*), and that the event stream arrives byte for
   byte. Both run under the interposer preload. Prints PASS or
   FAIL and exits non-zero on failure. */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/input.h>
#include <linux/uinput.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifdef __GLIBC__
extern ssize_t __read_chk(int fd, void *buf, size_t nbytes, size_t buflen);
#endif

static const struct { unsigned short type, code; int value; } CYCLE[] = {
    { EV_KEY, BTN_A, 1 }, { EV_SYN, SYN_REPORT, 0 },
    { EV_KEY, BTN_A, 0 }, { EV_SYN, SYN_REPORT, 0 },
    { EV_ABS, ABS_X, 1234 }, { EV_SYN, SYN_REPORT, 0 },
};
#define NCYC (int)(sizeof(CYCLE) / sizeof(CYCLE[0]))
#define DEVNAME "Selkies Test Pad"

static int run_creator(int rd, int wr) {
    int fd = open("/dev/uinput", O_RDWR | O_NONBLOCK);
    if (fd < 0) { dprintf(2, "creator open: %s\n", strerror(errno)); return 1; }
    ioctl(fd, UI_SET_EVBIT, EV_KEY); ioctl(fd, UI_SET_EVBIT, EV_ABS); ioctl(fd, UI_SET_EVBIT, EV_SYN);
    ioctl(fd, UI_SET_KEYBIT, BTN_A); ioctl(fd, UI_SET_KEYBIT, BTN_GAMEPAD);
    ioctl(fd, UI_SET_ABSBIT, ABS_X);
    struct uinput_abs_setup abs = { .code = ABS_X };
    abs.absinfo.minimum = -32767; abs.absinfo.maximum = 32767;
    ioctl(fd, UI_ABS_SETUP, &abs);
    struct uinput_setup us;
    memset(&us, 0, sizeof us);
    us.id.bustype = BUS_USB; us.id.vendor = 0x1234; us.id.product = 0x5678; us.id.version = 0x0111;
    snprintf(us.name, sizeof us.name, "%s", DEVNAME);
    if (ioctl(fd, UI_DEV_SETUP, &us) < 0) { dprintf(2, "UI_DEV_SETUP: %s\n", strerror(errno)); return 1; }
    if (ioctl(fd, UI_DEV_CREATE, 0) < 0) { dprintf(2, "UI_DEV_CREATE: %s\n", strerror(errno)); return 1; }
    /* With no force-feedback request queued, a uinput fd is idle: poll() reports
       nothing and a non-blocking read() is EAGAIN, never a readable EOF that
       would spin an application waiting on it. */
    struct pollfd pfd = { .fd = fd, .events = POLLIN };
    int prc = poll(&pfd, 1, 50);
    struct input_event probe;
    ssize_t rn = read(fd, &probe, sizeof probe);
    int rerr = errno;
    if (prc != 0 || rn != -1 || rerr != EAGAIN) {
        dprintf(2, "creator fd not idle: poll=%d revents=%#x read=%zd errno=%s\n",
                prc, pfd.revents, rn, strerror(rerr));
        return 1;
    }
    /* A child forked before exec that closes its inherited copy (as launchers
       do) must neither hang nor tear down the creator's device, which the
       consumer then opens and reads. */
    pid_t kid = fork();
    if (kid < 0) return 1;
    if (kid == 0) { alarm(5); close(fd); _exit(0); }
    int kst = 0;
    waitpid(kid, &kst, 0);
    if (!WIFEXITED(kst) || WEXITSTATUS(kst) != 0) {
        dprintf(2, "forked child closing the creator fd did not exit cleanly (status %#x)\n", kst);
        return 1;
    }
    char sys[64] = {0};
    ioctl(fd, UI_GET_SYSNAME(sizeof sys), sys);
    if (getenv("SELKIES_JS_SOCKET_PATH") && strcmp(sys, "event3000") != 0) {
        dprintf(2, "stale event3000 socket was not reclaimed (got %s)\n", sys);
        return 1;
    }
    dprintf(wr, "%s\n", sys);
    char go = 0;
    if (read(rd, &go, 1) != 1) return 1;
    for (int rep = 0; rep < 100; rep++) {
        for (int i = 0; i < NCYC; i++) {
            struct input_event ev;
            memset(&ev, 0, sizeof ev);
            ev.type = CYCLE[i].type; ev.code = CYCLE[i].code; ev.value = CYCLE[i].value;
            if (write(fd, &ev, sizeof ev) != (ssize_t)sizeof ev) { dprintf(2, "write: %s\n", strerror(errno)); return 1; }
        }
        usleep(20000);
    }
    return 0;
}

/* Whether `node` (a basename) appears in both a readdir and a scandir listing
   of /dev/input: SDL in a sandbox without udev finds devices only that way. */
static int listed(const char *node) {
    int in_readdir = 0, in_scandir = 0;
    DIR *d = opendir("/dev/input");
    if (d) {
        struct dirent *e;
        while ((e = readdir(d)) != NULL) if (strcmp(e->d_name, node) == 0) in_readdir = 1;
        closedir(d);
    }
    struct dirent **list = NULL;
    int n = scandir("/dev/input", &list, NULL, alphasort);
    for (int i = 0; i < n; i++) {
        if (strcmp(list[i]->d_name, node) == 0) in_scandir = 1;
        free(list[i]);
    }
    free(list);
    dprintf(2, "listing %s: readdir=%d scandir=%d\n", node, in_readdir, in_scandir);
    return in_readdir && in_scandir;
}

/* Whether `path`, and `fd` open on it, are the character device an evdev node
   is, input major and the node's number from evdev's first minor: SDL skips a node stat()
   fails on and tells devices apart by st_rdev, and libinput matches an open
   fd to its node by fstat(). */
static int forged(const char *path, int fd, int num) {
    struct stat by_path, by_link, by_fd;
    memset(&by_path, 0, sizeof by_path); memset(&by_link, 0, sizeof by_link); memset(&by_fd, 0, sizeof by_fd);
    int got = stat(path, &by_path) == 0 && lstat(path, &by_link) == 0 && fstat(fd, &by_fd) == 0;
    dev_t want = makedev(13, 64 + (unsigned)num);
    int ok = got && S_ISCHR(by_path.st_mode) && S_ISCHR(by_link.st_mode) && S_ISCHR(by_fd.st_mode) &&
             by_path.st_rdev == want && by_link.st_rdev == want && by_fd.st_rdev == want;
    dprintf(2, "node %s: stat %o %u:%u lstat %o %u:%u fstat %o %u:%u (%d)\n", path,
            (unsigned)by_path.st_mode, major(by_path.st_rdev), minor(by_path.st_rdev),
            (unsigned)by_link.st_mode, major(by_link.st_rdev), minor(by_link.st_rdev),
            (unsigned)by_fd.st_mode, major(by_fd.st_rdev), minor(by_fd.st_rdev), ok);
    return ok;
}

static int run_consumer(int rd, int wr) {
    char sys[64] = {0};
    FILE *f = fdopen(rd, "r");
    if (!f) return 1;
    int got = fgets(sys, sizeof sys, f) != NULL;
    fclose(f);
    if (!got) return 1;
    sys[strcspn(sys, "\n")] = 0;
    char path[128];
    snprintf(path, sizeof path, "/dev/input/%s", sys);
    int fd = -1;
    for (int t = 0; t < 200 && fd < 0; t++) { fd = open(path, O_RDONLY); if (fd < 0) usleep(10000); }
    if (fd < 0) { dprintf(2, "consumer open %s: %s\n", path, strerror(errno)); return 1; }
    int list_ok = listed(sys);
    char *end = NULL;
    long num = strncmp(sys, "event", 5) == 0 ? strtol(sys + 5, &end, 10) : -1;
    if (num < 0 || num > INT_MAX || end == sys + 5 || *end != 0) { dprintf(2, "consumer: %s is no event node\n", sys); return 1; }
    int node_ok = forged(path, fd, (int)num);

    char name[80] = {0}; ioctl(fd, EVIOCGNAME(sizeof name), name);
    struct input_id id; memset(&id, 0, sizeof id); ioctl(fd, EVIOCGID, &id);
    unsigned char keybits[(KEY_MAX / 8) + 1] = {0}; ioctl(fd, EVIOCGBIT(EV_KEY, sizeof keybits), keybits);
    struct input_absinfo ai; memset(&ai, 0, sizeof ai); ioctl(fd, EVIOCGABS(ABS_X), &ai);
    int name_ok = strcmp(name, DEVNAME) == 0;
    int id_ok = id.vendor == 0x1234 && id.product == 0x5678;
    int key_ok = (keybits[BTN_A / 8] >> (BTN_A % 8)) & 1;
    int abs_ok = ai.minimum == -32767 && ai.maximum == 32767;
    dprintf(2, "identity: name='%s'(%d) vendor=%04x product=%04x(%d) BTN_A=%d absX[%d,%d](%d)\n",
            name, name_ok, id.vendor, id.product, id_ok, key_ok, ai.minimum, ai.maximum, abs_ok);

    int clock = CLOCK_MONOTONIC;
    int clock_ok = ioctl(fd, EVIOCSCLOCKID, &clock) == 0;

    char go = 1;
    if (write(wr, &go, 1) != 1) return 1;

    /* Slide a window over the stream; succeed on a full cycle match, so the
       accept and the first events racing cannot flake the check. */
    struct input_event win[NCYC];
    int have = 0, matched = 0;
    for (int loops = 0; loops < 4000 && !matched; loops++) {
        struct input_event ev;
        ssize_t n = read(fd, &ev, sizeof ev);
        if (n != (ssize_t)sizeof ev) { if (n < 0) usleep(2000); continue; }
        if (have < NCYC) win[have++] = ev;
        else { memmove(win, win + 1, sizeof(win) - sizeof(win[0])); win[NCYC - 1] = ev; }
        if (have == NCYC) {
            matched = 1;
            for (int i = 0; i < NCYC; i++)
                if (win[i].type != CYCLE[i].type || win[i].code != CYCLE[i].code || win[i].value != CYCLE[i].value)
                    { matched = 0; break; }
        }
    }
    /* Stamped as they were written, on the clock chosen above. */
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    long age = now.tv_sec - (long)win[NCYC - 1].input_event_sec;
    clock_ok = clock_ok && age >= 0 && age <= 10;
    dprintf(2, "stream match=%d age=%lds(%d)\n", matched, age, clock_ok);
#ifdef __GLIBC__
    /* The read() of a program built with _FORTIFY_SOURCE is served as the plain one is. */
    struct input_event fortified;
    memset(&fortified, 0, sizeof fortified);
    ssize_t fn = __read_chk(fd, &fortified, sizeof fortified, sizeof fortified);
    age = now.tv_sec - (long)fortified.input_event_sec;
    dprintf(2, "fortified read=%zd age=%lds\n", fn, age);
    clock_ok = clock_ok && fn == (ssize_t)sizeof fortified && age >= -10 && age <= 10;
#endif
    close(fd);
    return (matched && clock_ok && name_ok && id_ok && key_ok && abs_ok && list_ok && node_ok) ? 0 : 1;
}

static volatile sig_atomic_t hold_stop;
static void hold_onterm(int sig) { (void)sig; hold_stop = 1; }

/* Creates a gamepad-capable device, or a tablet, and holds it open, printing its node name,
   so a separate udev/scan check can observe it. On a signal it closes the
   device (the graceful teardown that unlinks its socket) and exits. */
static int run_hold(int tablet) {
    signal(SIGTERM, hold_onterm);
    signal(SIGINT, hold_onterm);
    int fd = open("/dev/uinput", O_RDWR | O_NONBLOCK);
    if (fd < 0) { dprintf(2, "hold open: %s\n", strerror(errno)); return 1; }
    ioctl(fd, UI_SET_EVBIT, EV_KEY); ioctl(fd, UI_SET_EVBIT, EV_ABS); ioctl(fd, UI_SET_EVBIT, EV_SYN);
    if (tablet) ioctl(fd, UI_SET_KEYBIT, BTN_TOOL_PEN);
    else { ioctl(fd, UI_SET_KEYBIT, BTN_GAMEPAD); ioctl(fd, UI_SET_KEYBIT, BTN_SOUTH); }
    ioctl(fd, UI_SET_ABSBIT, ABS_X);
    struct uinput_setup us;
    memset(&us, 0, sizeof us);
    us.id.bustype = BUS_USB; us.id.vendor = 0x0aaa; us.id.product = 0x0bbb; us.id.version = 1;
    snprintf(us.name, sizeof us.name, "%s", DEVNAME);
    ioctl(fd, UI_DEV_SETUP, &us);
    if (ioctl(fd, UI_DEV_CREATE, 0) < 0) { dprintf(2, "hold UI_DEV_CREATE: %s\n", strerror(errno)); return 1; }
    char sys[64] = {0};
    ioctl(fd, UI_GET_SYSNAME(sizeof sys), sys);
    printf("%s\n", sys);
    fflush(stdout);
    while (!hold_stop) pause();
    close(fd);
    return 0;
}

/* Leaves a socket file nobody accepts on at `num`, as a creator that died
   without unlinking it does, with its descriptor beside it. */
static void plant_stale(const char *dir, int num) {
    char path[512];
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    snprintf(a.sun_path, sizeof a.sun_path, "%.80s/selkies_event%d.sock", dir, num);
    if (bind(s, (struct sockaddr *)&a, sizeof a) == 0) listen(s, 1);
    close(s);
    snprintf(path, sizeof path, "%s/selkies_event%d.desc", dir, num);
    FILE *f = fopen(path, "w");
    if (f) { fputs("stale", f); fclose(f); }
}

/* Watches /dev/input with inotify the way SDL does without udev, starts a
   creator, and opens the node from the first event that names it: the node has
   to be openable as soon as it is announced. */
static int run_watch(const char *self) {
    int in = inotify_init1(IN_CLOEXEC);
    if (in < 0 || inotify_add_watch(in, "/dev/input", IN_CREATE | IN_DELETE | IN_MOVED_TO | IN_MOVED_FROM | IN_ATTRIB) < 0) {
        dprintf(2, "inotify on /dev/input: %s\n", strerror(errno));
        return 1;
    }
    pid_t kid = fork();
    if (kid < 0) return 1;
    if (kid == 0) {
        prctl(PR_SET_PDEATHSIG, SIGTERM);
        int nul = open("/dev/null", O_WRONLY);
        dup2(nul, 1);
        dup2(nul, 2);
        execl("/proc/self/exe", self, "hold", (char *)NULL);
        _exit(127);
    }
    int opened = 0;
    alarm(10);
    char buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    while (!opened) {
        ssize_t n = read(in, buf, sizeof buf);
        if (n <= 0 || (size_t)n > sizeof buf) break;
        /* Each record is read only where it lies wholly inside what was read. */
        for (size_t off = 0; off + sizeof(struct inotify_event) <= (size_t)n && !opened;) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            if (ev->len > (size_t)n - off - sizeof(struct inotify_event)) break;
            if (ev->len && strncmp(ev->name, "event", 5) == 0 && (ev->mask & (IN_CREATE | IN_MOVED_TO))) {
                char path[300];
                snprintf(path, sizeof path, "/dev/input/%s", ev->name);
                int fd = open(path, O_RDONLY | O_NONBLOCK);
                dprintf(2, "watch: %s mask=%#x open=%s\n", ev->name, ev->mask, fd >= 0 ? "ok" : strerror(errno));
                if (fd >= 0) { opened = 1; close(fd); }
            }
            off += sizeof(struct inotify_event) + ev->len;
        }
    }
    kill(kid, SIGTERM);
    waitpid(kid, NULL, 0);
    printf("%s (watch)\n", opened ? "PASS" : "FAIL");
    return opened ? 0 : 1;
}

/* `churn`: a device withdrawn as readers connect to it. Every teardown has to end, whatever the
   accept thread was in the middle of. */
static int run_churn(void) {
    pid_t readers[4];
    for (int i = 0; i < 4; i++) {
        readers[i] = fork();
        if (readers[i] != 0) continue;
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        for (;;) {
            int fd = open("/dev/input/event3000", O_RDONLY | O_NONBLOCK);
            if (fd >= 0) close(fd);
        }
    }
    alarm(20);
    for (int i = 0; i < 1000; i++) {
        int fd = open("/dev/uinput", O_RDWR);
        ioctl(fd, UI_SET_EVBIT, EV_KEY);
        if (ioctl(fd, UI_DEV_CREATE, 0) != 0) dprintf(2, "UI_DEV_CREATE: %s\n", strerror(errno));
        usleep((useconds_t)(i % 7) * 20);
        close(fd);
    }
    for (int i = 0; i < 4; i++) kill(readers[i], SIGKILL);
    printf("PASS (churn)\n");
    return 0;
}

/* `plug`: devices plugged and unplugged one after another, each opened by a watcher of
   /dev/input as its node appears, as SDL does without udev. None may be missed. */
static int run_plug(void) {
    int in = inotify_init1(IN_NONBLOCK);
    if (in < 0 || inotify_add_watch(in, "/dev/input", IN_CREATE | IN_MOVED_TO | IN_DELETE) < 0) {
        dprintf(2, "inotify: %s\n", strerror(errno));
        return 1;
    }
    pid_t kid = fork();
    if (kid == 0) {
        close(in);
        prctl(PR_SET_PDEATHSIG, SIGTERM);
        for (int i = 0; i < 300; i++) {
            int fd = open("/dev/uinput", O_RDWR);
            ioctl(fd, UI_SET_EVBIT, EV_KEY);
            ioctl(fd, UI_DEV_CREATE, 0);
            usleep(30000);
            close(fd);
            usleep(3000);
        }
        _exit(0);
    }
    int plugged = 0, missed = 0, there = 0, opened = 0;
    char buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    alarm(40);
    while (kill(kid, 0) == 0) {
        struct pollfd pfd = { .fd = in, .events = POLLIN };
        if (poll(&pfd, 1, 200) == 0 && waitpid(kid, NULL, WNOHANG) == kid) break;
        ssize_t n = read(in, buf, sizeof buf);
        for (ssize_t off = 0; n > 0 && off + (ssize_t)sizeof(struct inotify_event) <= n;) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            off += (ssize_t)sizeof(struct inotify_event) + ev->len;
            if (off > n || !ev->len || strncmp(ev->name, "event", 5) != 0) continue;
            if (ev->mask & IN_DELETE) {
                if (there) { plugged++; missed += !opened; }
                there = opened = 0;
                continue;
            }
            char path[300];
            snprintf(path, sizeof path, "/dev/input/%s", ev->name);
            int fd = open(path, O_RDONLY | O_NONBLOCK);
            there = 1;
            if (fd >= 0) { opened = 1; close(fd); }
        }
    }
    printf("%s (plug: %d of %d missed)\n", plugged == 300 && missed == 0 ? "PASS" : "FAIL", missed, plugged);
    return 0;
}

/* `peer <binary>` runs the consumer as that binary (`consume <rd> <wr>`), so a
   creator of one word size can be read by a consumer of the other, as the
   32-bit Steam client's virtual gamepads are read by 64-bit games. */
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "hold") == 0) return run_hold(argc > 2 && strcmp(argv[2], "tablet") == 0);
    if (argc > 1 && strcmp(argv[1], "watch") == 0) return run_watch(argv[0]);
    if (argc > 1 && strcmp(argv[1], "churn") == 0) return run_churn();
    if (argc > 1 && strcmp(argv[1], "plug") == 0) return run_plug();
    if (argc > 3 && strcmp(argv[1], "consume") == 0) return run_consumer(atoi(argv[2]), atoi(argv[3]));
    const char *peer = (argc > 2 && strcmp(argv[1], "peer") == 0) ? argv[2] : NULL;
    const char *dir = getenv("SELKIES_JS_SOCKET_PATH");
    if (dir) plant_stale(dir, 3000);
    int c2p[2], p2c[2];
    if (pipe(c2p) || pipe(p2c)) return 2;
    pid_t pid = fork();
    if (pid < 0) return 2;
    if (pid == 0) {
        close(c2p[1]); close(p2c[0]);
        if (peer) {
            /* The peer is an executable file, resolved before it is run. */
            char real[PATH_MAX];
            if (!realpath(peer, real) || access(real, X_OK) != 0) _exit(127);
            char rd[16], wr[16];
            snprintf(rd, sizeof rd, "%d", c2p[0]);
            snprintf(wr, sizeof wr, "%d", p2c[1]);
            execl(real, real, "consume", rd, wr, (char *)NULL);
            _exit(127);
        }
        _exit(run_consumer(c2p[0], p2c[1]));
    }
    close(c2p[0]); close(p2c[1]);
    int crc = run_creator(p2c[0], c2p[1]);
    close(c2p[1]);
    close(p2c[0]);
    int st = 0;
    waitpid(pid, &st, 0);
    int urc = WIFEXITED(st) ? WEXITSTATUS(st) : 1;
    int ok = (crc == 0 && urc == 0);
    printf("%s (creator=%d consumer=%d)\n", ok ? "PASS" : "FAIL", crc, urc);
    return ok ? 0 : 1;
}
