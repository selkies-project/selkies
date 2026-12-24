#include <libudev.h>
#include <stdio.h>
#include <string.h>
/* Scans the "input" subsystem (or the one named as the argument) and reports
 * how many devices it holds, how many carry ID_INPUT_JOYSTICK, and how many
 * are Selkies virtual pads, then the devnode of each device on its own line,
 * and which are tablets or are not found again by their device number. A
 * second argument scans again in the same process for every line of input. */
static void scan(struct udev *u, const char *subsystem) {
    struct udev_enumerate *e = udev_enumerate_new(u);
    udev_enumerate_add_match_subsystem(e, subsystem);
    udev_enumerate_scan_devices(e);
    struct udev_list_entry *le, *list = udev_enumerate_get_list_entry(e);
    int n = 0, joy = 0, virt = 0;
    udev_list_entry_foreach(le, list) {
        struct udev_device *d = udev_device_new_from_syspath(u, udev_list_entry_get_name(le));
        if (!d) continue;
        n++;
        const char *j = udev_device_get_property_value(d, "ID_INPUT_JOYSTICK");
        const char *dn = udev_device_get_devnode(d);
        const char *sp = udev_device_get_syspath(d);
        if (sp && strncmp(sp, "/sys/devices/virtual/selkies_pad", 32) == 0) virt++;
        if (j && *j == '1') { joy++; printf("  joystick: %s\n", dn ? dn : "(no devnode)"); }
        const char *t = udev_device_get_property_value(d, "ID_INPUT_TABLET");
        if (t && *t == '1') printf("  tablet: %s\n", dn ? dn : "(no devnode)");
        struct udev_device *again = dn ? udev_device_new_from_devnum(u, 'c', udev_device_get_devnum(d)) : NULL;
        const char *same = again ? udev_device_get_devnode(again) : NULL;
        if (dn && (!same || strcmp(same, dn) != 0)) printf("  lost: %s\n", dn);
        if (again) udev_device_unref(again);
        printf("DEV %s %s\n", sp, dn ? dn : "-");
        udev_device_unref(d);
    }
    udev_enumerate_unref(e);
    printf("RESULT input_devs=%d joydevs=%d virtual=%d\n", n, joy, virt);
    fflush(stdout);
}

int main(int argc, char **argv) {
    const char *subsystem = argc > 1 ? argv[1] : "input";
    struct udev *u = udev_new();
    if (!u) { printf("udev_new failed\nRESULT joydevs=-1\n"); return 1; }
    scan(u, subsystem);
    if (argc > 2)
        for (int c; (c = getchar()) != EOF;)
            if (c == '\n') scan(u, subsystem);
    udev_unref(u);
    return 0;
}
