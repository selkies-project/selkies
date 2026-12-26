/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * A desktop a client's picture and input can be measured on: four fields of
 * one color each over the whole screen, whatever size it takes.
 *
 *   x11_fields DISPLAY
 *
 *   red  | green
 *   -----+-------
 *   blue | yellow
 *
 * It prints one line per event: "size W H" at the start and each time the
 * screen changes, "press B X Y" and "release B X Y" for the pointer's buttons,
 * and "text T" for each key that writes something. Built and run by
 * scripts/ci/verify-client-session.sh.
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>

static const unsigned long FIELDS[4] = {0xc82828, 0x28a03c, 0x283cc8, 0xdcc828};

static void paint(Display *dpy, Window win, GC gc, int width, int height)
{
    for (int i = 0; i < 4; i++) {
        int x = i % 2 ? width / 2 : 0, y = i / 2 ? height / 2 : 0;
        XSetForeground(dpy, gc, FIELDS[i]);
        XFillRectangle(dpy, win, gc, x, y, width - x, height - y);
    }
}

int main(int argc, char **argv)
{
    Display *dpy = argc == 2 ? XOpenDisplay(argv[1]) : NULL;
    if (!dpy) {
        fprintf(stderr, "usage: x11_fields DISPLAY\n");
        return 2;
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    int screen = DefaultScreen(dpy);
    int width = DisplayWidth(dpy, screen), height = DisplayHeight(dpy, screen);
    Window root = RootWindow(dpy, screen);
    XSetWindowAttributes attrs = {
        .override_redirect = True,
        .event_mask = ExposureMask | ButtonPressMask | ButtonReleaseMask | KeyPressMask,
    };
    Window win = XCreateWindow(dpy, root, 0, 0, width, height, 0, CopyFromParent, InputOutput,
                               CopyFromParent, CWOverrideRedirect | CWEventMask, &attrs);
    GC gc = XCreateGC(dpy, win, 0, NULL);
    XSelectInput(dpy, root, StructureNotifyMask);
    XMapRaised(dpy, win);
    XSync(dpy, False);
    XSetInputFocus(dpy, win, RevertToPointerRoot, CurrentTime);
    printf("size %d %d\n", width, height);
    for (;;) {
        XEvent ev;
        XNextEvent(dpy, &ev);
        if (ev.type == ConfigureNotify && ev.xconfigure.window == root) {
            width = ev.xconfigure.width;
            height = ev.xconfigure.height;
            XResizeWindow(dpy, win, width, height);
            paint(dpy, win, gc, width, height);
            printf("size %d %d\n", width, height);
        } else if (ev.type == Expose && ev.xexpose.count == 0) {
            paint(dpy, win, gc, width, height);
        } else if (ev.type == ButtonPress || ev.type == ButtonRelease) {
            printf("%s %u %d %d\n", ev.type == ButtonPress ? "press" : "release", ev.xbutton.button,
                   ev.xbutton.x_root, ev.xbutton.y_root);
        } else if (ev.type == KeyPress) {
            char text[16];
            int length = XLookupString(&ev.xkey, text, sizeof text, NULL, NULL);
            if (length > 0 && (unsigned char)text[0] >= ' ' && text[0] != 0x7f)
                printf("text %.*s\n", length, text);
        } else if (ev.type == MappingNotify) {
            XRefreshKeyboardMapping(&ev.xmapping);
        }
    }
}
