/* Sample one synthetic marker on the private outer Wine display. Never
 * write any images. The marker is a frame counter in the low 24 bits. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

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
    unsigned n,x,y,duration;
    char tail;
    if (argc!=4 || !name || !owned || strcmp(name,owned)
        || sscanf(name,":%u%c",&n,&tail)!=1 || n<300 || n>=3000
        || sscanf(argv[1],"%u%c",&x,&tail)!=1 || x>1916
        || sscanf(argv[2],"%u%c",&y,&tail)!=1 || y>1076
        || sscanf(argv[3],"%u%c",&duration,&tail)!=1 || duration<1 || duration>120)
        return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DefaultDepth(d,0)!=24 || DisplayWidth(d,0)!=1920 || DisplayHeight(d,0)!=1080)
        return 3;
    Window root=DefaultRootWindow(d);
    puts("before_us,seen_us,frame");
    uint64_t due=now_ns();
    uint64_t until=due+(uint64_t)duration*1000000000;
    for (;;) {
        uint64_t start=now_ns();
        XImage *image=XGetImage(d,root,x,y,4,4,0xffffff,ZPixmap);
        uint64_t end=now_ns();
        if (!image || image->red_mask!=0xff0000 || image->green_mask!=0xff00 || image->blue_mask!=0xff)
            return 4;
        unsigned long id=XGetPixel(image,0,0)&0xffffff;
        for (int j=0;j<4;j++) for (int i=0;i<4;i++)
            if ((XGetPixel(image,i,j)&0xffffff)!=id)
                return 5;
        XDestroyImage(image);
        printf("%llu,%llu,%lu\n",(unsigned long long)(start/1000),(unsigned long long)(end/1000),id);
        if (end>=until) break;
        due+=1000000;
        if (end>=due) due=end+1000000;
        struct timespec t={.tv_sec=due/1000000000,.tv_nsec=due%1000000000};
        int ret;
        do ret=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&t,NULL); while(ret==EINTR);
        if (ret) return 6;
    }
    XCloseDisplay(d);
    return 0;
}
