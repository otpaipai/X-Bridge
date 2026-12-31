/* A WM and a client issue independent requests with a controlled gap. */
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>

static void fill(Display *d, Window w, unsigned long rgb, unsigned height) {
    GC gc = DefaultGC(d, DefaultScreen(d));
    XSetForeground(d, gc, rgb);
    XFillRectangle(d, w, gc, 0, 0, 320, height);
    XSync(d, False);
}

int main(void) {
    Display *wm = XOpenDisplay(NULL), *app = XOpenDisplay(NULL);
    if (!wm || !app) return 1;
    Window root = DefaultRootWindow(wm);
    Window under = XCreateSimpleWindow(wm, root, 10, 10, 320, 240, 0, 0, 0x416900);
    XMapWindow(wm, under);
    fill(wm, under, 0x416900, 240);
    Window frame = XCreateSimpleWindow(wm, root, 40, 40, 160, 100, 0, 0, 0);
    XSync(wm, False);
    Window body = XCreateSimpleWindow(app, frame, 0, 16, 160, 84, 0, 0, 0);
    XMapWindow(app, body);
    XSetWindowAttributes attrs = { .override_redirect = True, .background_pixel = 0 };
    Window menu = XCreateWindow(app, root, 60, 60, 96, 80, 0, CopyFromParent,
                                InputOutput, CopyFromParent, CWOverrideRedirect | CWBackPixel, &attrs);
    XSync(app, False);
    setbuf(stdout, NULL);
    puts("ready");
    for (int c; (c = getchar()) != EOF;) {
        switch (c) {
        case 'm': XMapWindow(wm, frame); fill(wm, frame, 0xd55a01, 16); break;
        case 'p': fill(app, body, 0x1122cc, 84); break;
        case 'u': XUnmapWindow(wm, frame); break;
        case 's': XMapSubwindows(app, root); break;
        case 'b': XMapRaised(app, menu); break;
        case 'g': fill(app, menu, 0x5a88ee, 80); break;
        case 'h': XUnmapWindow(app, menu); break;
        case 'x': XDestroyWindow(app, menu); break;
        case 'q': return 0;
        default: return 2;
        }
        XSync(wm, False);
        XSync(app, False);
        puts("ok");
    }
    return 0;
}
