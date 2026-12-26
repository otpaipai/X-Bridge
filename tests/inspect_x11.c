// Local-only independent check of held input. Never inject input here.
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xfixes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <poll.h>
int main(int argc, char **argv) {
    const char *name = getenv("DISPLAY");
    const char *owned = getenv("XB_TEST_DISPLAY");
    unsigned number = 0;
    char tail;
    if (!name || !owned || strcmp(owned,name) || !getenv("XAUTHORITY") ||
        sscanf(name,":%u%c",&number,&tail)!=1 || number >= 65536)
        return 2;
    Display *d=XOpenDisplay(name);
    if (!d) return 1;
    if (argc==2 && (!strcmp(argv[1],"noise") || !strcmp(argv[1],"noise-buffered"))) {
        // A deterministic high-entropy frame, beside the button fixture.
        // No screen pixels or local inputs are captured.
        const int width=720, height=740;
        XSetWindowAttributes a={.override_redirect=True};
        Window w=XCreateWindow(d,DefaultRootWindow(d),10,32,width,height,0,
                               CopyFromParent,InputOutput,CopyFromParent,CWOverrideRedirect,&a);
        XImage *im=XCreateImage(d,DefaultVisual(d,0),DefaultDepth(d,0),
                                ZPixmap,0,NULL,width,height,32,0);
        if (!im || !(im->data=calloc(height,im->bytes_per_line))) return 3;
        int buffered=!strcmp(argv[1],"noise-buffered");
        Drawable surface=buffered?XCreatePixmap(d,w,width,height,DefaultDepth(d,0)):w;
        XMapRaised(d,w);
        setvbuf(stdout,NULL,_IONBF,0);
        unsigned value=41;
        do {
            for (int y=0;y<height;++y)
                for (int x=0;x<width;++x) {
                    value^=value<<13;
                    value^=value>>17;
                    value^=value<<5;
                    XPutPixel(im,x,y,value&0xffffff);
                }
            XPutImage(d,surface,DefaultGC(d,0),im,0,0,0,0,width,height);
            if (buffered)
                XCopyArea(d,surface,w,DefaultGC(d,0),0,0,width,height,0,0);
            XSync(d,False);
            puts("ready");
        } while (getchar()=='n');
        if (buffered) XFreePixmap(d,surface);
        XDestroyImage(im);
        XCloseDisplay(d);
        return 0;
    }
    if (argc==2 && !strcmp(argv[1],"grab")) {
        // Hold a *private* X server like a wireframe WM, only until the
        // matching button release. Both timeout paths close this connection.
        XSetWindowAttributes a={
            .override_redirect=True, .background_pixel=0x004830,
            .event_mask=ButtonPressMask | ButtonReleaseMask,
        };
        Window w=XCreateWindow(d,DefaultRootWindow(d),755,380,220,140,0,
                              CopyFromParent,InputOutput,CopyFromParent,
                              CWOverrideRedirect|CWBackPixel|CWEventMask,&a);
        XMapRaised(d,w);
        XSync(d,False);
        setvbuf(stdout,NULL,_IONBF,0);
        puts("ready");
        XEvent e;
        XWindowEvent(d,w,ButtonPressMask,&e);
        unsigned button=e.xbutton.button;
        alarm(5);
        XGrabServer(d);
        XSync(d,False);
        printf("grabbed %u\n",button);
        struct pollfd fd={ConnectionNumber(d),POLLIN,0};
        int success=0;
        while (XPending(d) || poll(&fd,1,1800)>0) {
            XNextEvent(d,&e);
            if (e.type==ButtonRelease && e.xbutton.button==button) {
                success=1;
                break;
            }
        }
        XUngrabServer(d);
        XSync(d,False);
        alarm(0);
        puts(success?"released":"watchdog");
        XCloseDisplay(d);
        return 0;
    }
    if (argc==2 && !strcmp(argv[1],"cursor")) {
        XFixesCursorImage *c=XFixesGetCursorImage(d);
        if (!c) return 7;
        unsigned visible=0;
        for (unsigned i=0;i<c->width*(unsigned)c->height;++i)
            visible+=(c->pixels[i]>>24)!=0;
        printf("%u %u %u %u %u\n",c->width,c->height,c->xhot,c->yhot,visible);
        XFree(c);
        XCloseDisplay(d);
        return 0;
    }
    if (argc==2 && !strcmp(argv[1],"buttons")) {
        // Receive events only on our own test surface. XQueryPointer's
        // five-button core mask cannot establish whether 8 and 9 arrived.
        XSetWindowAttributes a={
            .override_redirect=True, .background_pixel=0x12665c,
            .event_mask=ButtonPressMask | ButtonReleaseMask,
        };
        Window w=XCreateWindow(d,DefaultRootWindow(d),755,380,220,140,0,
                              CopyFromParent,InputOutput,CopyFromParent,
                              CWOverrideRedirect|CWBackPixel|CWEventMask,&a);
        char bits[3*17]={0};
        for (int y=0;y<17;++y)
            for (int x=0;x<23;++x)
                if (y==6 || x==20) bits[3*y+x/8]|=1U<<(x%8);
        Pixmap cross=XCreateBitmapFromData(d,w,bits,23,17);
        XColor fg={.red=0xffff,.green=0xcaca,.blue=0x8383}, bg={0};
        Cursor cursor=XCreatePixmapCursor(d,cross,cross,&fg,&bg,20,6);
        XDefineCursor(d,w,cursor);
        XFreeCursor(d,cursor);
        XFreePixmap(d,cross);
        XMapRaised(d,w);
        XSync(d,False);
        setvbuf(stdout,NULL,_IONBF,0);
        puts("ready");
        for (;;) {
            XEvent event;
            XNextEvent(d,&event);
            if (event.type==ButtonPress || event.type==ButtonRelease)
                printf("%c%u\n",event.type==ButtonPress?'P':'R',event.xbutton.button);
        }
    }
    if (argc==2 && !strcmp(argv[1],"screen")) {
        int width=DisplayWidth(d,0), height=DisplayHeight(d,0);
        XImage *im=XGetImage(d,DefaultRootWindow(d),0,0,width,height,0xffffff,ZPixmap);
        if (!im || im->bits_per_pixel!=32 || im->byte_order!=LSBFirst ||
            im->bytes_per_line!=width*4) return 4;
        size_t pixels=(size_t)width*height;
        for (size_t i=0;i<pixels;i++) im->data[i*4+3]=(char)255;
        if (fwrite(im->data,4,pixels,stdout)!=pixels) return 5;
        XDestroyImage(im);
        XCloseDisplay(d);
        return 0;
    }
    char keys[32];
    Window root,child;
    int x,y,winx,winy;
    unsigned mask=0;
    XQueryKeymap(d, keys);
    if (!XQueryPointer(d,DefaultRootWindow(d),&root,&child,&x,&y,&winx,&winy,&mask))
        return 3;
    printf("%d %d %d %d\n",x,y, !!(keys[50/8]&(1<<(50%8))), !!(mask & Button1Mask));
    XCloseDisplay(d);
    return 0;
}
