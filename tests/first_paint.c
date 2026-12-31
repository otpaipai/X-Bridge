/* A WM and a client issue independent requests with a controlled gap. */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>
#include <sys/shm.h>
#include <stdio.h>
#include <stdlib.h>

static void fill(Display *d, Window w, unsigned long rgb, unsigned height) {
    GC gc = DefaultGC(d, DefaultScreen(d));
    XSetForeground(d, gc, rgb);
    XFillRectangle(d, w, gc, 0, 0, 320, height);
    XSync(d, False);
}

static void black(Display *d, Window w) {
    XShmSegmentInfo s = {0};
    XImage *im = XShmCreateImage(d, DefaultVisual(d, 0), 24, ZPixmap, NULL, &s, 96, 80);
    if (!im) exit(3);
    s.shmid = shmget(IPC_PRIVATE, im->bytes_per_line * 80, IPC_CREAT | 0600);
    if (s.shmid < 0) exit(4);
    im->data = s.shmaddr = shmat(s.shmid, NULL, 0);
    if (s.shmaddr == (void *)-1 || !XShmAttach(d, &s)) {
        shmctl(s.shmid, IPC_RMID, NULL);
        exit(5);
    }
    XSync(d, False);
    shmctl(s.shmid, IPC_RMID, NULL);
    XShmPutImage(d, w, DefaultGC(d, 0), im, 0, 0, 0, 0, 96, 80, False);
    XShmDetach(d, &s);
    XSync(d, False);
    shmdt(s.shmaddr);
    im->data = NULL;
    XDestroyImage(im);
}

int main(void) {
    Display *wm = XOpenDisplay(NULL), *app = XOpenDisplay(NULL);
    if (!wm || !app) return 1;
    Window root = DefaultRootWindow(wm);
    XSetWindowBackgroundPixmap(wm, root, None);
    XSetForeground(wm, DefaultGC(wm, 0), 0x5577aa);
    XFillRectangle(wm, root, DefaultGC(wm, 0), 0, 0, 800, 400);
    Window under = XCreateSimpleWindow(wm, root, 10, 10, 320, 240, 0, 0, 0x416900);
    XMapWindow(wm, under);
    fill(wm, under, 0x416900, 240);
    Window frame = XCreateSimpleWindow(wm, root, 40, 40, 160, 100, 0, 0, 0);
    Window plate = XCreateSimpleWindow(wm, frame, 0, 16, 160, 84, 0, 0, 0);
    XMapWindow(wm, plate);
    XSync(wm, False);
    Window body = XCreateSimpleWindow(app, frame, 0, 16, 160, 84, 0, 0, 0);
    XMapWindow(app, body);
    XSetWindowAttributes attrs = { .override_redirect = True, .background_pixel = 0 };
    Window menu = XCreateWindow(app, root, 60, 60, 96, 80, 0, CopyFromParent,
                                InputOutput, CopyFromParent, CWOverrideRedirect | CWBackPixel, &attrs);
    XSync(app, False);
    Window cache[40];
    setbuf(stdout, NULL);
    puts("ready");
    for (int c; (c = getchar()) != EOF;) {
        switch (c) {
        case 'r': XResizeWindow(wm, frame, 168, 106); break;
        case 'a': XReparentWindow(app, body, plate, 0, 0); XMapWindow(app, body); break;
        case 'c': XClearWindow(app, menu); break;
        case 'z': black(app, menu); break;
        case 't':
            for (int i = 0; i < 40; ++i) {
                cache[i] = XCreateSimpleWindow(app, root, 400, 80, 50, 50, 0, 0, 0);
                XMapWindow(app, cache[i]);
                XUnmapWindow(app, cache[i]);
            }
            break;
        case 'd':
            for (int i = 0; i < 40; ++i) XDestroyWindow(app, cache[i]);
            break;
        case 'w': {
            XImage *im = XGetImage(wm, root, 415, 95, 1, 1, AllPlanes, ZPixmap);
            if (!im || (XGetPixel(im, 0, 0) & 0xffffff) != 0x5577aa) return 6;
            XDestroyImage(im);
            break;
        }
        case 'm': XMapWindow(wm, frame); fill(wm, frame, 0xd55a01, 16); break;
        case 'p': fill(app, body, 0x1122cc, 84); break;
        case 'u': XUnmapWindow(wm, frame); break;
        case 's': XMapSubwindows(app, root); break;
        case 'j': XMoveWindow(app, menu, 400, 80); break;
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
