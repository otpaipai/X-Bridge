/* Read a synthetic 16x1 scroll ruler on a guarded test display. There
 * is no page capture or browser instrumentation. The high byte identifies
 * the fixture. The other two bytes are a single content row number. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static uint64_t now_us(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC,&t)) exit(2);
    return (uint64_t)t.tv_sec*1000000 + t.tv_nsec/1000;
}

int main(int argc,char **argv) {
    const char *name=getenv("DISPLAY"), *guard=getenv("XB_TEST_DISPLAY");
    int number,x,y,seconds;
    char rest;
    if (argc!=4 || !name || !guard || strcmp(name,guard) || !getenv("XAUTHORITY") ||
        sscanf(name,":%d%c",&number,&rest)!=1 || number<0 || number>=65536 ||
        sscanf(argv[1],"%d%c",&x,&rest)!=1 || sscanf(argv[2],"%d%c",&y,&rest)!=1 ||
        sscanf(argv[3],"%d%c",&seconds,&rest)!=1 || seconds<1 || seconds>12) return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DefaultDepth(d,0)!=24) return 3;
    int width=DisplayWidth(d,0),height=DisplayHeight(d,0);
    if (!((width==1280 && height==800) ||
         (width==1920 && height==1080 && getenv("WINEPREFIX"))) ||
        x<0 || x>width-16 || y<0 || y>=height) return 3;
    Window root=DefaultRootWindow(d);
    puts("before_us,seen_us,position");
    uint64_t due=now_us(),end=due+seconds*1000000;
    int first=1;
    for (;;) {
        uint64_t start=now_us();
        XImage *im=XGetImage(d,root,x,y,16,1,0xffffff,ZPixmap);
        uint64_t now=now_us();
        if (!im || im->red_mask!=0xff0000 || im->green_mask!=0xff00 ||
            im->blue_mask!=255) return 4;
        unsigned long row=XGetPixel(im,0,0)&0xffffff;
        if (row>>16 != 0x7a || (row&65535)>=14400) return 5;
        for (int i=1;i<16;++i) if ((XGetPixel(im,i,0)&0xffffff)!=row) return 6;
        XDestroyImage(im);
        printf("%"PRIu64",%"PRIu64",%lu\n",start,now,row&65535);
        if (first) {
            fputs("ready\n",stderr);
            first=0;
        }
        if (now>=end) break;
        due+=1000;
        if (due<=now) due=now+1000;
        struct timespec ts={.tv_sec=due/1000000,.tv_nsec=(due%1000000)*1000};
        int rc;
        do rc=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL); while (rc==EINTR);
        if (rc) return 7;
    }
    XCloseDisplay(d);
    return 0;
}
