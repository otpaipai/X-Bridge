/* Measure synthetic clicks through the real application and viewer. Both
 * processes use CLOCK_MONOTONIC on this one host. Only the two synthetic
 * counters are read. Never select events on the root window. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>
#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifdef XB_TEST_PATH_CHANGE
/* Keep the button beside the ticker. Use the same button at each time. */
enum { X=940,Y=180,W=192,H=144, MAGIC=0xa00000 };
static const unsigned buttons[]={1,1,1};
#else
enum { X=220,Y=170,W=640,H=420, MAGIC=0xa00000 };
static const unsigned buttons[]={1,8,9};
#endif

/* Alternate Shift with plain clicks so a missed key-up is observable. */
static int shift(unsigned seq)
{
    return getenv("XB_TEST_SHIFT") && (seq&1);
}

static uint64_t now(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC,&t)) exit(2);
    return (uint64_t)t.tv_sec*1000000+t.tv_nsec/1000;
}

static void wait_until(uint64_t due)
{
    struct timespec t={.tv_sec=due/1000000,.tv_nsec=(due%1000000)*1000};
    int r;
    do r=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&t,NULL); while(r==EINTR);
    if (r) exit(2);
}

static unsigned marker(unsigned seq,unsigned button)
{
    return MAGIC | (seq<<4) | button;
}

static void target(Display *d)
{
    Window root=DefaultRootWindow(d);
    XSetWindowAttributes attr={.override_redirect=True,.background_pixel=0x132638,
        .event_mask=ButtonPressMask|ButtonReleaseMask};
    Window w=XCreateWindow(d,root,X,Y,W,H,0,CopyFromParent,InputOutput,CopyFromParent,
        CWOverrideRedirect|CWBackPixel|CWEventMask,&attr);
    XStoreName(d,w,"XB Button Clock");
    XMapRaised(d,w);
    GC gc=XCreateGC(d,w,0,NULL);
    XSetGraphicsExposures(d,gc,False);
    Pixmap grid=XCreatePixmap(d,w,W+256,H,24),back=XCreatePixmap(d,w,W,H,24);
    XSetForeground(d,gc,0x132638);
    XFillRectangle(d,grid,gc,0,0,W+256,H);
    XSetForeground(d,gc,0x395167);
    for (int x=0;x<W+256;x+=16) XDrawLine(d,grid,gc,x,0,x,H-1);
    for (int y=0;y<H;y+=16) XDrawLine(d,grid,gc,0,y,W+255,y);
    for (unsigned k=0;k<160;++k) {
        XSetForeground(d,gc,k%2?0x63e6c5:0xffb23e);
        XDrawRectangle(d,grid,gc,(79*k)%816,(33*k)%379,75,38);
    }
    puts("seq,button,received_us,submitted_us,synced_us,released_us");
    unsigned offset=0;
    for (unsigned seq=0;seq<60000;++seq) {
        XEvent e;
        unsigned b=0;
        uint64_t received=now();
        if (seq) {
            XWindowEvent(d,w,ButtonPressMask|ButtonReleaseMask,&e);
            received=now();
            b=e.xbutton.button;
            if (e.type!=ButtonPress || b!=buttons[(seq-1)%3] ||
                !!(e.xbutton.state&ShiftMask)!=shift(seq) ||
                e.xbutton.x!=W/2 || e.xbutton.y!=H/2) {
                fprintf(stderr,"unexpected test input %u %d %u at %d,%d\n",
                        seq,e.type,b,e.xbutton.x,e.xbutton.y);
                exit(4);
            }
            offset=(offset+(b==8?239:(b==9?17:9)))%256;
        }
        XCopyArea(d,grid,back,gc,offset,0,W,H,0,0);
        unsigned id=marker(seq,b);
        XSetForeground(d,gc,id);
        XFillRectangle(d,back,gc,0,0,8,8);
        XSetForeground(d,gc,id^0xffffff);
        XFillRectangle(d,back,gc,W-8,H-8,8,8);
        uint64_t start=now();
        XCopyArea(d,back,w,gc,0,0,W,H,0,0);
        XSync(d,False);
        uint64_t end=now();
        if (seq) {
            XWindowEvent(d,w,ButtonPressMask|ButtonReleaseMask,&e);
            if (e.type!=ButtonRelease || e.xbutton.button!=b ||
                !!(e.xbutton.state&ShiftMask)!=shift(seq)) exit(5);
        }
        printf("%u,%u,%"PRIu64",%"PRIu64",%"PRIu64",%"PRIu64"\n",
               seq,b,received,start,end,now());
        if (fflush(stdout)) exit(6);
        if (!seq) fprintf(stderr,"ready\n");
    }
}

static unsigned pixel(Display *d,int x,int y)
{
    XImage *image=XGetImage(d,DefaultRootWindow(d),x,y,3,3,0xffffff,ZPixmap);
    if (!image || image->red_mask!=0xff0000 || image->blue_mask!=0xff
        || image->green_mask!=0xff00) exit(7);
    unsigned id=XGetPixel(image,0,0)&0xffffff;
    for (int j=0;j<3;++j) for (int i=0;i<3;++i)
        if ((XGetPixel(image,i,j)&0xffffff)!=id) id=0x1000000;
    XDestroyImage(image);
    return id;
}

static int seen(Display *d,int x,int y,unsigned id)
{
    return pixel(d,x+2,y+2)==id && pixel(d,x+W-5,y+H-5)==(id^0xffffff);
}

static int probe(Display *d,int x,int y,unsigned cycles)
{
#ifdef XB_TEST_PATH_CHANGE
    /* Absolute offsets from 1.5 s before the final switch, in ms. */
    static const unsigned offsets[]={0,1500,2000,3000};
    uint64_t cut;
    char extra;
    const char *stamp=getenv("XB_BRIDGE_TEST_CUT");
    if (cycles!=1 || !stamp || sscanf(stamp,"%"SCNu64"%c",&cut,&extra)!=1 ||
        cut<now()+4000000 || cut>now()+180000000) return 2;
    wait_until(cut-3000000);
    const unsigned trials=sizeof(offsets)/sizeof(offsets[0]);
#else
    static const unsigned gaps[]={7,48,205,22,103,312};
    const unsigned trials=18*cycles;
#endif
    if (x<0 || y<0 || x+W>DisplayWidth(d,0) || y+H>DisplayHeight(d,0) ||
        !seen(d,x,y,marker(0,0))) return 8;
    XTestFakeMotionEvent(d,0,x+W/2,y+H/2,0);
    XSync(d,False);
    wait_until(now()+300000);
    puts("seq,button,gap_ms,sent_us,flushed_us,previous_us,seen_us,samples");
    unsigned previous=marker(0,0);
    for (unsigned seq=1;seq<=trials;++seq) {
        unsigned b=buttons[(seq-1)%3];
#ifdef XB_TEST_PATH_CHANGE
        unsigned gap=seq==1?0:offsets[seq-1]-offsets[seq-2];
        wait_until(cut-1500000+1000*offsets[seq-1]);
#else
        unsigned gap=gaps[((seq-1)/3)%6];
        wait_until(now()+1000*gap);
#endif
        if (!seen(d,x,y,previous)) return 9;
        uint64_t sent=now();
        if ((shift(seq) && !XTestFakeKeyEvent(d,50,True,0)) ||
            !XTestFakeButtonEvent(d,b,True,0) || !XTestFakeButtonEvent(d,b,False,0) ||
            (shift(seq) && !XTestFakeKeyEvent(d,50,False,0)))
            return 10;
        XFlush(d);
        uint64_t flushed=now(),last=sent,due=sent;
        unsigned count=0;
        for (;;) {
            ++count;
            uint64_t start=now();
            if (seen(d,x,y,marker(seq,b))) break;
            last=start;
            if (last-sent>3000000) {
                fprintf(stderr,"marker timeout %u %u\n",seq,b);
                return 11;
            }
            due+=1000;
            if (last>=due) due=last+1000;
            wait_until(due);
        }
        uint64_t visible=now();
        printf("%u,%u,%u,%"PRIu64",%"PRIu64",%"PRIu64",%"PRIu64",%u\n",
               seq,b,gap,sent,flushed,last,visible,count);
        if (fflush(stdout)) return 12;
        previous=marker(seq,b);
    }
    return 0;
}

int main(int argc,char **argv)
{
    const char *display=getenv("DISPLAY"), *owned=getenv("XB_TEST_DISPLAY");
    unsigned n,cycles;
    int x,y;
    char extra;
    if (!display || !owned || strcmp(display,owned) || !getenv("XAUTHORITY") ||
        sscanf(display,":%u%c",&n,&extra)!=1 || n>=65536) return 2;
    Display *d=XOpenDisplay(display);
    if (!d || DefaultDepth(d,0)!=24 || DisplayWidth(d,0)<X+W || DisplayHeight(d,0)<Y+H)
        return 3;
    int status=2;
    if (argc==2 && !strcmp(argv[1],"target")) target(d);
    if (argc==5 && !strcmp(argv[1],"probe") &&
        sscanf(argv[2],"%d%c",&x,&extra)==1 && x>=0 && x<8192 &&
        sscanf(argv[3],"%d%c",&y,&extra)==1 && y>=0 && y<8192 &&
        sscanf(argv[4],"%u%c",&cycles,&extra)==1 && cycles>=1 && cycles<=100)
        status=probe(d,x,y,cycles);
    XCloseDisplay(d);
    return status;
}
