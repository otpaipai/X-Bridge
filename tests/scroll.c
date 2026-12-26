/* An ARGB child on an opaque root forces Xorg automatic redirection. The
 * application uploads fresh pixels, never an XCopyArea. A marker identifies
 * each completed image. The fixture only accepts the private test display. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { W=640,H=420,X=270,Y=170 };

static uint32_t pattern(unsigned x, unsigned y) {
    if (x%41==0 || y%31==0) return 0xff65738a;
    if ((x/13+y/7)%17==0) return 0xffe8ba51;
    unsigned k=(x/7*131+y/5*67+x/31*41+y/13*43);
    return 0xff183040 | ((k*3917U)&0x7f7f7f);
}

static void draw(Display *d,Window window,GC gc,XImage *image,int index,int px,int py) {
    uint32_t *out=(uint32_t *)image->data;
    int scale=index==9 ? 2 : 1;
    for (int y=0;y<H;y++) {
        for (int x=0;x<W;x++) {
            uint32_t color=pattern((x+px)*scale,(y+py)*scale);
            if (x>=312 && x<332 && y>=180 && y<199) color=0xff7f3b8a;
            if (x>=8+index*15 && x<16+index*15 && y>=6 && y<14) color=0xffef497d;
            *out++=color;
        }
    }
    XPutImage(d,window,gc,image,0,0,0,0,W,H);
    XSync(d,False);
}

int main(void) {
    const char *name=getenv("DISPLAY"),*owned=getenv("XB_TEST_DISPLAY");
    unsigned display;
    char tail;
    if (!name || !owned || strcmp(name,owned) || !getenv("XAUTHORITY") ||
        sscanf(name,":%u%c",&display,&tail)!=1 || display>=65536) return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DefaultDepth(d,0)!=24 || DisplayWidth(d,0)!=1280 || DisplayHeight(d,0)!=800)
        return 3;
    XVisualInfo info;
    if (!XMatchVisualInfo(d,0,32,TrueColor,&info)) return 4;
    Window root=DefaultRootWindow(d);
    Colormap map=XCreateColormap(d,root,info.visual,AllocNone);
    XSetWindowAttributes attr={.override_redirect=True,.colormap=map,.border_pixel=0,
                              .background_pixel=0xff142738,.event_mask=ButtonPressMask|ButtonReleaseMask};
    Window win=XCreateWindow(d,root,X,Y,W,H,0,32,InputOutput,info.visual,
        CWOverrideRedirect|CWColormap|CWBorderPixel|CWBackPixel|CWEventMask,&attr);
    XStoreName(d,win,"XBridge composite");
    XImage *image=XCreateImage(d,info.visual,32,ZPixmap,0,calloc(W*H,4),W,H,32,0);
    if (!image || !image->data || image->byte_order!=LSBFirst || image->bytes_per_line!=W*4)
        return 5;
    GC gc=XCreateGC(d,win,0,NULL);
    int index=0,px=100,py=100;
    XMapRaised(d,win);
    draw(d,win,gc,image,index,px,py);
    puts("ready");
    fflush(stdout);
    for (;;) {
        XEvent e;
        XNextEvent(d,&e);
        if (e.type!=ButtonPress) continue;
        switch(e.xbutton.button) {
            case 9: px+=37; break;
            case 8: px-=37; break;
            case 4: py+=23; break;
            case 5: py-=23; break;
            case 1: break;
            default: return 6;
        }
        if (px<0 || px>400 || py<0 || py>400) return 7;
        index=(index+1)%10;
        draw(d,win,gc,image,index,px,py);
    }
}
