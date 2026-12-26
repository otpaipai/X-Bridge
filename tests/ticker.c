/* Independent X11 clock for the loopback RTT experiment. One CopyArea makes
 * each numbered drawing visible. No client reads or user inputs pace it. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <errno.h>
#include <poll.h>
#include <unistd.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum { W=640, H=420, X=220, Y=170 };
static uint64_t now_ns(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC,&t))
        exit(2);
    return (uint64_t)t.tv_sec*1000000000+t.tv_nsec;
}

int main(int argc,char **argv)
{
    const char *name=getenv("DISPLAY"), *owned=getenv("XB_TEST_DISPLAY");
    char tail;
    unsigned display;
    unsigned duration=0,period_us=16000;
    const char *period=getenv("XB_TEST_PERIOD_US");
    if (period && (sscanf(period,"%u%c",&period_us,&tail)!=1 ||
                   period_us<8000 || period_us>100000)) return 2;
    uint64_t step=period_us*1000ULL;
    int align=getenv("XB_TEST_ALIGN")!=NULL;
    if (argc!=1 && !(argc==3 && !strcmp(argv[1],"--hold-after")
            && sscanf(argv[2],"%u%c",&duration,&tail)==1 && duration>=1 && duration<=180))
        return 2;
    if (!name || !owned || strcmp(name,owned) || !getenv("XAUTHORITY") ||
        sscanf(name,":%u%c",&display,&tail)!=1 || display>=65536)
        return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DefaultDepth(d,0)!=24 || DisplayWidth(d,0)<X+W || DisplayHeight(d,0)<Y+H)
        return 3;
    Window root=DefaultRootWindow(d);
    XSetWindowAttributes attr={.override_redirect=True, .background_pixel=0x142738};
    Window w=XCreateWindow(d,root,X,Y,W,H,0,CopyFromParent,InputOutput,CopyFromParent,
                           CWOverrideRedirect|CWBackPixel,&attr);
    XStoreName(d,w,"XBridge TICK");
    GC gc=XCreateGC(d,w,0,NULL);
    XSetGraphicsExposures(d,gc,False);
    Pixmap grid=XCreatePixmap(d,w,W+256,H,24);
    Pixmap back=XCreatePixmap(d,w,W,H,24);
    XSetForeground(d,gc,0x142738);
    XFillRectangle(d,grid,gc,0,0,W+256,H);
    XSetForeground(d,gc,0x417d8f);
    for (int x=0;x<W+256;x+=32)
        XDrawLine(d,grid,gc,x,0,x,H-1);
    for (int y=0;y<H;y+=24)
        XDrawLine(d,grid,gc,0,y,W+255,y);
    for (int k=0;k<95;++k) {
        XSetForeground(d,gc,(k%2)?0xf0b74f:0x25cbb0);
        XDrawRectangle(d,grid,gc,(71*k)%819,(31*k)%371,74,36);
    }
    XMapRaised(d,w);
    XSync(d,False);
    puts(align ? "frame,submitted_us,synced_us,due_us,adjustments" : "frame,submitted_us,synced_us");
    unsigned adjustments=0;
    uint64_t due=now_ns();
    uint64_t until=due+(uint64_t)duration*1000000000;
    for (unsigned frame=1;frame<0xffffff;++frame) {
        XCopyArea(d,grid,back,gc,(frame*4)%256,0,W,H,0,0);
        XSetForeground(d,gc,frame);
        XFillRectangle(d,back,gc,0,0,8,8);
        XSetForeground(d,gc,frame^0xffffff);
        XFillRectangle(d,back,gc,W-8,H-8,8,8);
        uint64_t begin=now_ns();
        XCopyArea(d,back,w,gc,0,0,W,H,0,0);
        XSync(d,False);
        uint64_t end=now_ns();
        printf("%u,%llu,%llu",frame,(unsigned long long)(begin/1000),(unsigned long long)(end/1000));
        if (align) printf(",%llu,%u",(unsigned long long)(due/1000),adjustments);
        putchar('\n');
        if (fflush(stdout)) return 4;
        if (duration && end>=until) {
            fprintf(stderr,"held %u\n",frame);
            for (;;) {
                XEvent event;
                XNextEvent(d,&event);
            }
        }
        due+=step;
        if (end>=due) {
            /* A descheduled producer may miss one or more periods. Skip
             * those deadlines without silently rephasing a calibrated run.
             * Ordinary uncalibrated workloads keep the previous cadence. */
            if (align) due+=((end-due)/step+1)*step;
            else due=end+step;
        }
        /* The optional fixture changes phase once during each warmup.
         * There is no feedback or further adjustment during measurement. */
        if (align) {
            struct pollfd f={.fd=STDIN_FILENO,.events=POLLIN};
            if (poll(&f,1,0)>0) {
                uint64_t phase;
                if (read(STDIN_FILENO,&phase,sizeof(phase))!=sizeof(phase) || phase>=step)
                    return 6;
                due+=(phase+step-due%step)%step;
                adjustments++;
            }
        }
        struct timespec deadline={.tv_sec=due/1000000000,.tv_nsec=due%1000000000};
        int ret;
        do ret=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&deadline,NULL); while (ret==EINTR);
        if (ret) return 5;
    }
    return 0;
}
