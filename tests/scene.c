// Deterministic X11 workload. The test driver controls the display and barriers.
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xrender.h>
#include <X11/extensions/XShm.h>
#include <X11/extensions/shape.h>
#include <xcb/xcb.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/shm.h>
#include <time.h>

enum { WIDTH = 1920, HEIGHT = 1080, WW = 840, WH = 544 };
static Display *d;
static Window root;
static GC gc;
static Atom marker;
static unsigned long frame;
static uint64_t start;
static uint32_t seed = 0x58425231;
static const char *oracle;
void text_cases(Display *d, Window root, GC gc, void (*barrier)(const char *));

static void fail(const char *s)
{
    fprintf(stderr, "scene failed at frame %lu: %s\n", frame + 1, s);
    exit(1);
}

static uint64_t now(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t))
        fail("clock_gettime");
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static uint32_t random32(void)
{
    seed = seed * 1664525u + 1013904223u;
    return seed;
}

static void barrier(const char *name)
{
    ++frame;
    XChangeProperty(d, root, marker, XA_CARDINAL, 32, PropModeReplace,
                    (unsigned char *)&frame, 1);
    XSync(d, False);
    uint64_t elapsed = now() - start;
    if (oracle) {
        char path[4096];
        int n = snprintf(path, sizeof(path), "%s/%06lu.bgra", oracle, frame);
        if (n <= 0 || (size_t)n >= sizeof(path))
            fail("invalid output directory");
        XImage *image = XGetImage(d, root, 0, 0, WIDTH, HEIGHT, 0xffffff, ZPixmap);
        if (!image || image->bits_per_pixel != 32 || image->byte_order != LSBFirst ||
            image->bytes_per_line != 4 * WIDTH || image->red_mask != 0xff0000 ||
            image->green_mask != 0xff00 || image->blue_mask != 0xff)
            fail("unexpected XGetImage format");
        // X depth 24 has an undefined fourth byte. Use opaque BGRA everywhere.
        for (size_t i = 3; i < (size_t)WIDTH * HEIGHT * 4; i += 4)
            image->data[i] = (char)255;
        FILE *out = fopen(path, "wb");
        if (!out || fwrite(image->data, 4, WIDTH * HEIGHT, out) != WIDTH * HEIGHT ||
            fclose(out))
            fail("writing oracle");
        XDestroyImage(image);
    }
    printf("%lu %s %llu\n", frame, name, (unsigned long long)elapsed);
    fflush(stdout);
    if (getchar() != '\n')
        fail("driver disconnected");
    start = now();
}

static void fill(Drawable to, int x, int y, unsigned w, unsigned h, unsigned color)
{
    XSetForeground(d, gc, color);
    XFillRectangle(d, to, gc, x, y, w, h);
}

static void copy(Drawable from, Drawable to, int x, int y, unsigned w, unsigned h,
                 int dx, int dy)
{
    XCopyArea(d, from, to, gc, x, y, w, h, dx, dy);
}

static void checked(xcb_connection_t *c, xcb_void_cookie_t cookie)
{
    xcb_generic_error_t *error = xcb_request_check(c, cookie);
    if (error || xcb_connection_has_error(c))
        fail("XCB error");
}

// Recycle the exact same wire XID, avoiding Xlib's internal allocator.
static void recycle_id(void)
{
    xcb_connection_t *c = xcb_connect(NULL, NULL);
    if (xcb_connection_has_error(c))
        fail("xcb_connect");
    xcb_pixmap_t p = xcb_generate_id(c);
    xcb_gcontext_t brush = xcb_generate_id(c);
    checked(c, xcb_create_gc_checked(c, brush, root, 0, NULL));
    for (int round = 0; round < 2; ++round) {
        uint32_t color = round ? 0xe52b41 : 0x47d2cf;
        xcb_rectangle_t rect = {0, 0, 92, 68};
        checked(c, xcb_create_pixmap_checked(c, 24, p, root, rect.width, rect.height));
        checked(c, xcb_change_gc_checked(c, brush, XCB_GC_FOREGROUND, &color));
        checked(c, xcb_poly_fill_rectangle_checked(c, p, brush, 1, &rect));
        checked(c, xcb_copy_area_checked(c, p, root, brush, 0, 0, 780, 44,
                                         rect.width, rect.height));
        barrier(round ? "xid-recreated" : "xid-original");
        checked(c, xcb_free_pixmap_checked(c, p));
    }
    checked(c, xcb_free_gc_checked(c, brush));
    xcb_disconnect(c);
    barrier("xid-freed");
}

static void unknown_ops(void)
{
    XSetFunction(d, gc, GXxor);
    fill(root, 35, 47, 122, 115, 0xd42619);
    XSetLineAttributes(d, gc, 3, LineOnOffDash, CapButt, JoinMiter);
    XDrawLine(d, root, gc, 56, 29, 639, 159);
    XSetFunction(d, gc, GXcopy);
    barrier("xor-dashed-line");

    XRenderPictFormat *format = XRenderFindVisualFormat(d, DefaultVisual(d, 0));
    if (!format)
        fail("XRender unavailable");
    Picture picture = XRenderCreatePicture(d, root, format, 0, NULL);
    XRenderColor color = {0x1f00, 0x7000, 0x2000, 0x9100};
    XRenderFillRectangle(d, PictOpOver, picture, &color, 303, 245, 177, 93);
    XRenderFreePicture(d, picture);
    barrier("render-over");

    if (!XShmQueryExtension(d))
        fail("MIT-SHM unavailable");
    XShmSegmentInfo shm = {0};
    XImage *im = XShmCreateImage(d, DefaultVisual(d, 0), 24, ZPixmap, NULL, &shm, 134, 97);
    if (!im)
        fail("XShmCreateImage");
    shm.shmid = shmget(IPC_PRIVATE, im->bytes_per_line * im->height, IPC_CREAT | 0600);
    if (shm.shmid == -1)
        fail("shmget");
    im->data = shm.shmaddr = shmat(shm.shmid, NULL, 0);
    if (shmctl(shm.shmid, IPC_RMID, NULL) || shm.shmaddr == (void *)-1)
        fail("shmat");
    shm.readOnly = True;
    if (!XShmAttach(d, &shm))
        fail("XShmAttach");
    XSync(d, False);
    for (int y = 0; y < im->height; y++)
        for (int x = 0; x < im->width; x++)
            XPutPixel(im, x, y, random32() >> 8);
    if (!XShmPutImage(d, root, gc, im, 0, 0, 669, 205, 134, 97, False))
        fail("XShmPutImage");
    XSync(d, False);
    XShmDetach(d, &shm);
    XDestroyImage(im);
    shmdt(shm.shmaddr);
    barrier("shm-put");
}

static void rectangles(void)
{
    fill(root, 97, 51, 423, 290, 0x183247);
    fill(root, 245, 86, 176, 146, 0xd5951e);
    barrier("fill");
    Pixmap a = XCreatePixmap(d, root, 384, 240, 24);
    Pixmap b = XCreatePixmap(d, root, 448, 320, 24);
    fill(a, 0, 0, 384, 240, 0x0c1517);
    fill(b, 0, 0, 448, 320, 0x4c257f);
    for (int i = 0; i < 60; i++) {
        int x = random32() % 380;
        int y = random32() % 235;
        fill(a, x, y, 23, 11, random32() >> 8);
    }
    copy(a, b, 0, 0, 384, 240, 10, 23);
    copy(b, root, 0, 0, 448, 320, 130, 73);
    barrier("pixmap-chain");
    copy(root, root, 120, 63, 370, 236, 174, 80);
    copy(root, root, 158, 90, 308, 212, 102, 45);
    barrier("overlap-both");
    XRectangle clip[] = {{0, 0, 89, 191}, {123, 43, 100, 42}, {246, 100, 80, 141}};
    XSetClipRectangles(d, gc, 85, 30, clip, 3, Unsorted);
    fill(root, 70, 20, 320, 190, 0x24a35e);
    copy(b, root, 0, 0, 390, 305, 77, 25);
    copy(root, root, 53, 22, 390, 280, 89, 49);
    XSetClipMask(d, gc, None);
    barrier("clip-disjoint");
    copy(a, b, 0, 0, 334, 191, 20, 27);
    fill(a, 0, 0, 384, 240, 0xef9511);
    copy(b, root, 20, 27, 334, 191, 371, 278);
    barrier("copy-then-overwrite");
    XSetPlaneMask(d, gc, 0x00ff00);
    fill(b, 60, 75, 31, 39, 0x00ef00);
    XSetPlaneMask(d, gc, AllPlanes);
    copy(b, root, 30, 40, 100, 100, 13, 60);
    copy(b, root, 150, 150, 80, 80, 600, 400);
    XFreePixmap(d, a);
    XFreePixmap(d, b);
    barrier("invalid-source-subset");
    recycle_id();
    unknown_ops();
}

static Pixmap desktop_tile(void)
{
    Pixmap tile = XCreatePixmap(d, root, 59, 43, 24);
    fill(tile, 0, 0, 59, 43, 0x243850);
    fill(tile, 4, 5, 2, 2, 0x446471);
    fill(tile, 17, 12, 6, 8, 0x183959);
    fill(tile, 43, 42, 13, 1, 0x588395);
    return tile;
}

static Pixmap drawing_sized(int width, int height)
{
    Pixmap image = XCreatePixmap(d, root, width, height, 24);
    fill(image, 0, 0, width, height, 0x050509);
    for (int x = 0; x < width; x += 21)
        fill(image, x, 0, 1, height, 0x2a2131);
    for (int y = 0; y < height; y += 19)
        fill(image, 0, y, width, 1, 0x301937);
    for (int i = 0; i < (360 * width * height) / (WW * WH); ++i) {
        int x = random32() % (width - 45), y = random32() % (height - 18);
        fill(image, x, y, 45, 18, random32() >> 8);
        fill(image, x + 2, y + 2, 41, 14, 0x0c0f12);
    }
    return image;
}

static Pixmap drawing(void)
{
    return drawing_sized(WW, WH);
}

/* Two offscreen buffers. A visible viewport contains none of the right-hand
 * sentinel. The verifier checks that no offscreen fill or patch escapes. */
static void resources(void)
{
    enum { X = 250, Y = 140, W = 640, H = 420 };
    Pixmap a = drawing(), b = XCreatePixmap(d, root, WW, WH, 24);
    fill(a, 823, 0, 17, WH, 0xb67aed);
    fill(b, 0, 0, WW, WH, 0x295f87);
    barrier("offscreen-only");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("first-view");
    copy(a, root, 32, 0, W, H, X, Y);
    barrier("pan-right");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("pan-reverse");
    fill(a, 119, 128, 29, 17, 0x98aa32);
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("partial-update");
    fill(a, 431, 180, 45, 91, 0x18b9f3);
    copy(a, root, 0, 0, W, H, X, Y);
    fill(a, 445, 192, 7, 10, 0x233908);
    barrier("source-mutated-before-publish");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("reread-source");
    XSetPlaneMask(d, gc, 0xff0000);
    fill(a, 5, 35, 100, 80, 0xeea128);
    XSetPlaneMask(d, gc, AllPlanes);
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("masked-source");
    fill(a, 241, 213, 147, 69, 0x183a31);
    copy(a, root, 0, 0, W, H, X, Y);
    fill(root, X + 250, Y + 225, 12, 12, 0xf9c923);
    barrier("root-overwritten");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("repair-overwrite");
    XRectangle clips[] = {{0,0,138,74},{260,151,331,51},{533,288,107,132}};
    XSetClipRectangles(d, gc, X, Y, clips, 3, Unsorted);
    copy(a, root, 109, 99, W, H, X, Y);
    XSetClipMask(d, gc, None);
    barrier("clipped-pan");
    copy(b, root, 0, 0, W, H, X, Y);
    barrier("second-backbuffer");
    copy(a, b, 0, 0, W, H, 0, 0);
    copy(b, root, 0, 0, W, H, X, Y);
    barrier("cross-buffer");
    /* Swap by way of a temporary screen area. The source subsequently
     * changes, so these are ordered copies, not a common snapshot. */
    copy(a, root, 0, 0, 180, 155, 1010, 120);
    copy(b, a, 217, 240, 180, 155, 0, 0);
    copy(root, b, 1010, 120, 180, 155, 217, 240);
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("ordered-swap");
    copy(b, root, 0, 0, W, H, X + W, Y);
    barrier("show-second-again");
    XSetForeground(d, gc, 0xd9b01e);
    XSetBackground(d, gc, 0x0d1121);
    XCopyPlane(d, a, root, gc, 0, 0, W, H, X, Y, 0x40);
    barrier("copy-plane");
    barrier("reset-pixmaps");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("learn-after-reset");
    copy(a, root, 0, 0, W, H, X, Y);
    barrier("use-after-reset");
    XFreePixmap(d, a);
    XFreePixmap(d, b);
    barrier("free-buffers");
    recycle_id();

    /* Exceeds the single-surface pixel limit. Only touch a tiny region. */
    Pixmap huge = XCreatePixmap(d, root, 4112, 4096, 24);
    fill(huge, 0, 0, 190, 147, 0xc02831);
    copy(huge, root, 0, 0, 190, 147, X, Y);
    XFreePixmap(d, huge);
    barrier("over-budget");

    /* Five 56.25 MiB objects in a 256 MiB budget (4 fit = 225 MiB, 5th evicts).
     * Refresh A before E displaces B. B then comes back and displaces C. */
    Pixmap large[5];
    for (int i=0; i<5; i++) {
        large[i] = XCreatePixmap(d, root, 3840, 3840, 24);
        fill(large[i], 0, 0, 113, 93, 0x145638 + i * 0x181014);
    }
    copy(large[1], root, 0, 0, 113, 93, X+150, Y);
    copy(large[2], root, 0, 0, 113, 93, X+450, Y);
    copy(large[3], root, 0, 0, 113, 93, X+600, Y);
    copy(large[0], root, 0, 0, 113, 93, X, Y);
    barrier("budget-a-b");
    copy(large[0], root, 0, 0, 113, 93, X, Y);
    copy(large[4], root, 0, 0, 113, 93, X+300, Y);
    barrier("evict-b");
    copy(large[0], root, 0, 0, 113, 93, X, Y);
    copy(large[1], root, 0, 0, 113, 93, X+150, Y);
    barrier("return-b");
    for (int i=0; i<5; ++i)
        XFreePixmap(d, large[i]);
    barrier("budget-released");

    int major, minor;
    Bool shared = False;
    if (!XShmQueryVersion(d, &major, &minor, &shared) || !shared ||
        XShmPixmapFormat(d) != ZPixmap)
        fail("MIT-SHM shared pixmaps not available");
    enum { SW=224, SH=144 };
    XShmSegmentInfo shm = {0};
    shm.shmid = shmget(IPC_PRIVATE, SW*SH*4, IPC_CREAT | 0600);
    if (shm.shmid == -1)
        fail("shmget pixmap");
    shm.shmaddr = shmat(shm.shmid, NULL, 0);
    if (shmctl(shm.shmid, IPC_RMID, NULL) || shm.shmaddr == (void *)-1)
        fail("shmat pixmap");
    if (!XShmAttach(d, &shm))
        fail("XShmAttach pixmap");
    XSync(d, False);
    Pixmap sh = XShmCreatePixmap(d,root,shm.shmaddr,&shm,SW,SH,24);
    for (int i=0; i<2; ++i) {
        for (int j=0; j<SW*SH; ++j)
            ((uint32_t *)shm.shmaddr)[j] = i ? 0x125d86 : 0xf90c23;
        copy(sh, root, 0, 0, SW, SH, X, Y);
        barrier(i ? "shm-no-notification" : "shm-initial");
    }
    XFreePixmap(d, sh);
    XShmDetach(d, &shm);
    XSync(d, False);
    shmdt(shm.shmaddr);
}

// A normal X11 application. Its decoration and all drag operations are the
// window manager's. Only this private test client's content has a marker.
static void managed(int covered)
{
    int scale = DisplayWidth(d,0);
    int width = WW*scale/WIDTH, height = WH*scale/WIDTH;
    int left = 120*scale/WIDTH, top = 140*scale/WIDTH;
    Window app = XCreateSimpleWindow(d, root, left, top, width, height, 0, 0, 0);
    XSizeHints hints = { .flags = USPosition | USSize, .x=left, .y=top, .width=width, .height=height };
    XSetWMNormalHints(d, app, &hints);
    XStoreName(d, app, "XBridge DRAG");
    Pixmap image = drawing_sized(width,height);
    fill(image, 17, 23, 7, 7, 0xef497d);
    XSetWindowBackgroundPixmap(d, app, image);
    XFreePixmap(d, image);
    XMapRaised(d, app);
    if (covered) {
        XSetWindowAttributes attr={.override_redirect=True, .background_pixel=0x2a564f};
        Window cover=XCreateWindow(d, root, 494*scale/WIDTH, 295*scale/WIDTH,
                                  210*scale/WIDTH, 161*scale/WIDTH, 0,
                                  CopyFromParent,InputOutput,CopyFromParent,
                                  CWOverrideRedirect|CWBackPixel,&attr);
        XMapRaised(d, cover);
    }
    XSync(d, False);
    while (1) {
        XEvent event;
        XNextEvent(d, &event);
    }
}

/* A real client-side application receiving the two mouse side buttons.
 * Every event scrolls a plain X11 viewport by 32 px in the chosen direction. */
static void panning(void)
{
    XSetWindowAttributes attrs = {.override_redirect=True, .background_pixel=0x234562};
    Window app=XCreateWindow(d,root,220,170,640,420,0,CopyFromParent,
                            InputOutput,CopyFromParent,CWOverrideRedirect|CWBackPixel,&attrs);
    XStoreName(d,app,"XBridge PAN");
    XSelectInput(d,app,ButtonPressMask|ExposureMask);
    Pixmap canvas = drawing();
    fill(canvas, 313, 30, 7, 7, 0xef497d);
    XMapRaised(d,app);
    int x=0;
    for (;;) {
        XEvent event;
        XNextEvent(d,&event);
        if (event.type==ButtonPress) {
            if (event.xbutton.button==8 && x>=32)
                x-=32;
            else if (event.xbutton.button==9 && x<192)
                x+=32;
            else
                fail("unexpected pan button");
        }
        copy(canvas,app,x,0,640,420,0,0);
        XFlush(d);
    }
}

static void drag(unsigned repeats)
{
    static const int delta[][2] = {{20,0},{43,12},{92,39},{133,23},
                                   {133,56},{96,108},{54,108},{0,0}};
    Pixmap tile = desktop_tile();
    XSetWindowBackgroundPixmap(d, root, tile);
    XClearWindow(d, root);
    XFreePixmap(d, tile);
    Pixmap image = drawing();
    Window win = XCreateSimpleWindow(d, root, 120, 140, WW, WH, 0, 0, 0);
    XSetWindowBackgroundPixmap(d, win, image);
    XFreePixmap(d, image);
    XMapWindow(d, win);
    Window cover = XCreateSimpleWindow(d, root, 494, 295, 210, 161, 0, 0, 0x2a564f);
    barrier("drag-ready");
    for (int blocked = 0; blocked <= 1; ++blocked) {
        if (blocked) {
            XMapRaised(d, cover);
            barrier("cover-ready");
        }
        for (unsigned r = 0; r < repeats; ++r) {
            for (unsigned i = 0; i < sizeof(delta) / sizeof(*delta); ++i) {
                char label[32];
                snprintf(label, sizeof(label), "%s-%u", blocked ? "covered" : "clear", i + 1);
                XMoveWindow(d, win, 120 + delta[i][0], 140 + delta[i][1]);
                barrier(label);
            }
        }
    }
    XMoveWindow(d, win, -87, -51);
    barrier("edge-negative");
    XMoveWindow(d, win, 1610, 938);
    barrier("edge-positive");
    XMoveWindow(d, win, 120, 140);
    barrier("edge-return");
    XDestroyWindow(d, cover);
    XDestroyWindow(d, win);
    barrier("drag-finished");
}

static void raster_cases(void)
{
    for (int i=0; i<130; ++i)
        fill(root, i*7, 3, 7, 603, random32()>>8);
    barrier("raster-background");
    for (int i=0; i<16; ++i) {
        char label[20];
        XSetFunction(d,gc,i);
        XSetPlaneMask(d,gc,AllPlanes);
        fill(root, 10+i*13, 11+i, 604, 311, random32()>>8);
        XSetPlaneMask(d,gc,0xa5342e);
        fill(root, 14+i*17, 181+i, 522, 335, random32()>>8);
        XRectangle rectangles[]={{38,49,163,208},{182,52,240,79},{64,71,112,174}};
        XFillRectangles(d,root,gc,rectangles,3);
        XDrawLine(d,root,gc,28+i,90+i,829,575-i);
        snprintf(label,sizeof(label),"function-%02d",i);
        barrier(label);
    }
    XSetFunction(d,gc,GXxor);
    XSetForeground(d,gc,0xe21537);
    XSetPlaneMask(d,gc,AllPlanes);
    XSegment edges[1100];
    for (int i=0; i<1100; ++i) {
        int m=i%32, oct=(i/32)%8;
        int x=98+((i/256)%4)*180, y=220+((i/256)%4)*45;
        int dx=(oct&1 ? m : 32) * (oct&4 ? -1 : 1);
        int dy=(oct&1 ? 32 : m) * (oct&2 ? -1 : 1);
        edges[i] = (XSegment){x,y,x+dx,y+dy};
        if ((i/256)%2)
            edges[i]=(XSegment){x+dx,y+dy,x,y};
    }
    XDrawSegments(d,root,gc,edges,512);
    barrier("eight-octants");
    XPoint pts[]={{623,141},{781,300},{740,311},{740,311},{535,144},{623,141}};
    XDrawLines(d,root,gc,pts,5,CoordModeOrigin);
    barrier("open-xor");
    XDrawLines(d,root,gc,pts,6,CoordModeOrigin);
    barrier("closed-xor");
    XPoint delta[]={{232,163},{99,23},{-35,101},{-80,14},{16,-12}};
    XDrawLines(d,root,gc,delta,5,CoordModePrevious);
    barrier("relative-xor");
    XSetLineAttributes(d,gc,0,LineSolid,CapNotLast,JoinMiter);
    XSegment dots[]={{10,13,10,13},{34,93,33,194},{87,176,120,176},{90,41,140,91}};
    XDrawSegments(d,root,gc,dots,4);
    XDrawLines(d,root,gc,pts,5,CoordModeOrigin);
    barrier("not-last");
    XSetLineAttributes(d,gc,0,LineSolid,CapButt,JoinMiter);
    XDrawSegments(d,root,gc,dots,4);
    XDrawSegments(d,root,gc,dots,4);
    barrier("twice-xor");
    XDrawRectangle(d,root,gc,41,31,810,453);
    barrier("rectangle");
    XDrawRectangle(d,root,gc,41,31,810,453);
    barrier("rectangle-restored");
    XRectangle clip[]={{50,50,145,115},{280,90,61,95}};
    XSetClipRectangles(d,gc,0,0,clip,2,Unsorted);
    XDrawLine(d,root,gc,-11,18,626,212);
    fill(root,33,14,511,102,0x23a851);
    XSetClipMask(d,gc,None);
    barrier("disjoint-clip");
    XDrawLine(d,root,gc,-15,118,1371,530);
    barrier("clipped-edge");
    XSetFunction(d,gc,GXcopy);
    XFillPolygon(d,root,gc,pts,6,Complex,CoordModeOrigin);
    barrier("polygon");
    XSetFunction(d,gc,GXinvert);
    XDrawArc(d,root,gc,51,63,387,219,0,271*64);
    XFillArc(d,root,gc,250,249,132,143,45*64,248*64);
    barrier("invert-arcs");
    XSetLineAttributes(d,gc,5,LineDoubleDash,CapRound,JoinBevel);
    XDrawLines(d,root,gc,pts,6,CoordModeOrigin);
    XSetLineAttributes(d,gc,0,LineSolid,CapButt,JoinMiter);
    barrier("wide-double-dash");

    XSetFunction(d,gc,GXxor);
    XRenderPictFormat *fmt=XRenderFindVisualFormat(d,DefaultVisual(d,0));
    if (!fmt)
        fail("XRender format");
    Picture canvas=XRenderCreatePicture(d,root,fmt,0,NULL);
    XRenderColor tint={0x7900,0x2300,0xe900,0xa000};
    XRenderFillRectangle(d,PictOpOver,canvas,&tint,29,15,69,92);
    XRenderFreePicture(d,canvas);
    XDrawLine(d,root,gc,-23,24,92,106);
    fill(root,45,56,55,52,0x7ff5c3);
    XDrawLine(d,root,gc,10,10,185,163);
    XSetFunction(d,gc,GXcopy);
    copy(root,root,0,0,180,180,959,88);
    barrier("unknown-then-xor");

    Window app=XCreateSimpleWindow(d,root,1047,529,407,262,1,0,0x153645);
    XMapRaised(d,app);
    XSetForeground(d,gc,0xa2e4af);
    XDrawLine(d,app,gc,3,10,278,226);
    barrier("translated-line");
    Window popup=XCreateSimpleWindow(d,root,1191,603,92,94,0,0,0x2893af);
    XMapRaised(d,popup);
    XDrawLine(d,app,gc,5,8,265,242);
    barrier("partial-occlusion");
    XDestroyWindow(d,popup);
    XDestroyWindow(d,app);
    barrier("destroy-line-window");
    XDrawSegments(d,root,gc,edges,1100);
    barrier("dense-lines");

    /* A mixture of direct and clipped fb fast paths within one request
     * must be handled as a unit. A missing prefix cannot be elided. */
    XSegment mixed[]={{25,43,81,123},{-12,7,74,83},{96,118,192,150}};
    XSetFunction(d,gc,GXxor);
    XDrawSegments(d,root,gc,mixed,3);
    barrier("mixed-clipping");
    XRectangle regions[]={{0,0,251,194},{293,8,180,164},
                          {111,223,244,287},{400,305,481,215}};
    XSetClipRectangles(d,gc,0,0,regions,4,Unsorted);
    for (int i=0; i<16; ++i) {
        char label[32];
        XSetFunction(d,gc,i);
        XSetForeground(d,gc,random32()>>8);
        XSetPlaneMask(d,gc,(i&1) ? AllPlanes : random32()>>8);
        XSetLineAttributes(d,gc,0,LineSolid,(i&2) ? CapNotLast : CapButt,JoinMiter);
        for (unsigned j=0; j<256; ++j) {
            int x=(int)(random32()%1407)-339, y=(int)(random32()%1123)-273;
            int x2=(int)(random32()%1181)-200, y2=(int)(random32()%891)-114;
            if (j%29==0) x2=x;
            if (j%31==0) y2=y;
            edges[j]=(XSegment){x,y,x2,y2};
        }
        XDrawSegments(d,root,gc,edges,256);
        XPoint relative[]={{-54,-23},{139,173},{613,-48},{-277,240},{-434,66}};
        XDrawLines(d,root,gc,relative,5,CoordModePrevious);
        snprintf(label,sizeof(label),"clipped-function-%02d",i);
        barrier(label);
    }
    XSetFunction(d,gc,GXcopy);
    XSetPlaneMask(d,gc,AllPlanes);
    XSetClipMask(d,gc,None);
}

static void window_cases(void)
{
    Pixmap tile = desktop_tile();
    XSetWindowBackgroundPixmap(d, root, tile);
    XClearWindow(d, root);
    XFreePixmap(d, tile);
    Window framewin = XCreateSimpleWindow(d, root, 90, 110, WW, WH, 0, 0, 0x4a516c);
    Window content = XCreateSimpleWindow(d, framewin, 6, 26, WW-12, WH-32, 0, 0, 0x121613);
    Window cursor = XCreateSimpleWindow(d, content, 200, 110, 24, 24, 0, 0, 0xaca56c);
    Window floating = XCreateSimpleWindow(d, root, 520, 280, 140, 196, 1, 0x526b71, 0xa8bfbd);
    XMapWindow(d, cursor);
    XMapWindow(d, content);
    XMapWindow(d, framewin);
    for (int i=0; i<110; ++i)
        fill(content, 7+i*7, 4+(19*i)%400, 6, 37, random32()>>8);
    barrier("tree-ready");

    // Unknown content in a small part of the source must not invalidate
    // the rest. The first move covers its own source.
    XSetFunction(d, gc, GXxor);
    fill(content, 67, 86, 31, 39, 0x7b9452);
    XSetFunction(d, gc, GXcopy);
    XMoveWindow(d, framewin, 119, 120);
    barrier("update-in-motion");
    XSetFunction(d, gc, GXxor);
    fill(content, 60, 83, 20, 19, 0x4c3572);
    XSetFunction(d, gc, GXcopy);
    XMoveWindow(d, framewin, 205, 202);
    XMoveWindow(d, framewin, 101, 115);
    XMoveWindow(d, framewin, 204, 128);
    barrier("triple-reverse");
    XMoveWindow(d, cursor, 122, 87);
    XMapRaised(d, floating);
    barrier("popup");
    XMoveWindow(d, framewin, 257, 126);
    barrier("under-popup");
    XRectangle shape[] = {{0,0,88,192},{88,64,52,40}};
    XShapeCombineRectangles(d, floating, ShapeBounding, 0, 0, shape, 2, ShapeSet, Unsorted);
    XMoveWindow(d, framewin, 125, 135);
    barrier("shape-cut");
    XLowerWindow(d, floating);
    barrier("lower");
    XRaiseWindow(d, floating);
    XMoveResizeWindow(d, framewin, 60, 88, 600, 420);
    XMoveResizeWindow(d, content, 6, 26, 588, 388);
    barrier("resize-down");
    XResizeWindow(d, framewin, 916, 616);
    XResizeWindow(d, content, 904, 584);
    XMoveWindow(d, framewin, 838, 271);
    barrier("resize-and-cross-center");
    XReparentWindow(d, cursor, root, 1210, 416);
    XMoveWindow(d, framewin, 893, 354);
    barrier("reparent-to-root");
    XReparentWindow(d, cursor, content, 205, 122);
    XMoveWindow(d, framewin, 1810, -75);
    barrier("right-top-clip");
    XMoveWindow(d, framewin, -653, 829);
    barrier("left-bottom-clip");
    XMoveWindow(d, framewin, -1999, 88);
    barrier("outside-screen");
    XMoveWindow(d, framewin, 110, 89);
    barrier("return-to-screen");
    XDestroyWindow(d, floating);
    XDestroyWindow(d, framewin);
    barrier("destroy-tree");

    xcb_connection_t *c = xcb_connect(NULL, NULL);
    if (xcb_connection_has_error(c)) fail("xcb window generation");
    xcb_window_t win = xcb_generate_id(c);
    for (int i=0; i<2; i++) {
        uint32_t pixel = i ? 0x92546e : 0x36c18b;
        checked(c,xcb_create_window_checked(c,XCB_COPY_FROM_PARENT,win,root,
            41,31,266,212,0,XCB_WINDOW_CLASS_INPUT_OUTPUT,XCB_COPY_FROM_PARENT,
            XCB_CW_BACK_PIXEL,&pixel));
        checked(c,xcb_map_window_checked(c,win));
        barrier(i ? "window-xid-reused" : "window-xid-original");
        checked(c,xcb_destroy_window_checked(c,win));
    }
    xcb_disconnect(c);
    barrier("window-xid-gone");
}

static void
image_cases(void)
{
    enum { IW=703, IH=431, X=109, Y=153 };
    XImage *im=XCreateImage(d,DefaultVisual(d,0),24,ZPixmap,0,NULL,IW,IH,32,0);
    if (!im || im->bits_per_pixel!=32 || im->byte_order!=LSBFirst)
        fail("image layout");
    im->data=calloc(IH,im->bytes_per_line);
    if (!im->data)
        fail("image storage");
    const unsigned colors[]={1,2,3,4,5,16,17,256,257};
    for (unsigned i=0;i<sizeof(colors)/sizeof(colors[0]);++i) {
        unsigned n=colors[i];
        char name[64];
        snprintf(name,sizeof(name),"palette-%03u",n);
        for (int y=0; y<IH; ++y)
            for (int x=0; x<IW; ++x)
                XPutPixel(im,x,y,((((uint64_t)random32()*n)>>32)*0x79ab31U)&0xffffffU);
        XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
        barrier(name);
    }
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("same-again");
    for (int y=0; y<IH; ++y)
        for (int x=0; x<IW; ++x) {
            unsigned grid=(x%32==0 || y%32==0) ? 0x203040 : 0x03060a;
            XPutPixel(im,x,y,(x%71<5 && y%41<30) ? 0xfc9875 : grid);
        }
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("grid-upload");
    XPutPixel(im,IW-1,IH-1,0xcadfac);
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("last-pixel");
    for (int y=11; y<23; ++y)
        for (int x=17; x<53; ++x)
            XPutPixel(im,x,y,0xaa55cc);
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("small-edit");
    copy(root,root,X,Y,IW-1,IH,X+1,Y);
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("restore-after-copy");
    for (int y=0; y<IH; y+=2)
        XPutPixel(im,(13*y)%IW,y,0x101010);
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("fragmented");
    for (int y=0; y<IH; ++y)
        for (int x=0; x<IW; ++x)
            XPutPixel(im,x,y,random32()>>8);
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("noise");
    XPutImage(d,root,gc,im,0,0,X,Y,IW,IH);
    barrier("noise-repeated");
    XDestroyImage(im);
}

int main(int argc, char **argv)
{
    const char *display = getenv("DISPLAY"), *owned = getenv("XB_TEST_DISPLAY");
    unsigned n;
    char tail;
    if (!owned || !display || strcmp(display, owned) || !getenv("XAUTHORITY") ||
        sscanf(display, ":%u%c", &n, &tail) != 1 || n >= 65536)
        fail("use the isolated driver");
    oracle = getenv("XB_TEST_ORACLE");
    d = XOpenDisplay(display);
    int drag_app=argc==2 && (!strcmp(argv[1],"managed") || !strcmp(argv[1],"covered"));
    if (!d || DefaultDepth(d, 0)!=24)
        fail("display depth");
    int width=DisplayWidth(d,0), height=DisplayHeight(d,0);
    if ((width!=WIDTH || height!=HEIGHT) &&
        (!drag_app || !((width==2560 && height==1440) || (width==3840 && height==2160))))
        fail("display geometry");
    root = DefaultRootWindow(d);
    marker = XInternAtom(d, "_XBRIDGE_TEST_FRAME", False);
    gc = XCreateGC(d, root, 0, NULL);
    XSetGraphicsExposures(d, gc, False);
    if (drag_app)
        managed(!strcmp(argv[1],"covered"));
    if (argc==2 && !strcmp(argv[1],"panning"))
        panning();
    XSync(d, False);
    start = now();
    fill(root, 0, 0, WIDTH, HEIGHT, 0x101010);
    barrier("reset");
    if (argc == 2 && !strcmp(argv[1], "faults")) {
        for (int i = 0; i < 4; ++i) {
            fill(root, 12 + i * 3, 11, 50, 33, random32() >> 8);
            copy(root, root, 0, 0, 120, 100, 222, 333);
            barrier((const char *[]){"missing","stale","overflow","busy"}[i]);
            barrier("recover");
        }
    }
    else if (argc == 2 && !strcmp(argv[1], "windows"))
        window_cases();
    else if (argc == 2 && !strcmp(argv[1], "resources"))
        resources();
    else if (argc == 2 && !strcmp(argv[1], "raster"))
        raster_cases();
    else if (argc == 2 && !strcmp(argv[1], "text"))
        text_cases(d,root,gc,barrier);
    else if (argc == 2 && !strcmp(argv[1], "images"))
        image_cases();
    else if (argc == 2 && !strcmp(argv[1], "budget")) {
        /* 128 full-size fills fit in 16 * 7680 * 2160 pixels. The next
         * whole fill crosses the bound, far below the record count cap. */
        for (unsigned i = 0; i < 128; ++i)
            fill(root, 0, 0, WIDTH, HEIGHT, random32() >> 8);
        barrier("work-below");
        for (unsigned i = 0; i < 129; ++i)
            fill(root, 0, 0, WIDTH, HEIGHT, random32() >> 8);
        barrier("work-overflow");
        copy(root, root, 0, 0, 50, 50, 32, 12);
        barrier("after-overflow");
        /* Hit the 256 MiB transaction allocation limit exactly, then
         * exceed it. Only one 16 MiB object is alive at any time. */
        for (unsigned count = 16; count <= 17; ++count) {
            for (unsigned i = 0; i < count; ++i) {
                Pixmap p=XCreatePixmap(d,root,2048,2048,24);
                fill(p,0,0,12,12,random32() >> 8);
                XFreePixmap(d,p);
            }
            fill(root,1,1,10,10,0xcad123 + count);
            barrier(count == 16 ? "allocation-limit" : "allocation-overflow");
        }
        fill(root,5,7,20,20,0xedacba);
        barrier("after-allocation");
    }
    else {
        if (argc == 1)
            rectangles();
        drag(argc == 2 ? (unsigned)strtoul(argv[1], NULL, 10) : 1);
    }
    XFreeGC(d, gc);
    XCloseDisplay(d);
    return 0;
}
