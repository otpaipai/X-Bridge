/* Only for the private desktops created by tests/eda.py. Emit counts and
 * local monotonic timings, never send images or use the login display. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>
#include <inttypes.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

enum { X=340,Y=200,W=730,H=410,MIN_DELTA=256,STEP_US=8000 };
typedef struct {
    Display *d;
    int x,y;
    XImage *before,*last;
    uint64_t first,previous,last_change,max_gap;
    int count;
} Eye;

static uint64_t now_us(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC,&t)) exit(3);
    return (uint64_t)t.tv_sec*1000000 + t.tv_nsec/1000;
}

static int allowed(const char *name,const char *guard) {
    unsigned n;
    char end;
    return name && guard && !strcmp(name,guard) && getenv("XAUTHORITY") &&
        sscanf(name,":%u%c",&n,&end)==1 && n<65536;
}

static XImage *read_view(Eye *e) {
    XImage *im=XGetImage(e->d,DefaultRootWindow(e->d),X+e->x,Y+e->y,W,H,0xffffff,ZPixmap);
    if (!im || im->bits_per_pixel!=32 || im->byte_order!=LSBFirst ||
        im->bytes_per_line!=W*4 || im->red_mask!=0xff0000 || im->blue_mask!=255 ||
        im->green_mask!=0xff00) exit(4);
    return im;
}

static int diff(XImage *a,XImage *b,int limit) {
    uint32_t *p=(uint32_t *)a->data,*q=(uint32_t *)b->data;
    int n=0;
    for (int i=0;i<W*H;i++)
        if ((p[i]^q[i])&0xffffff && ++n>=limit) break;
    return n;
}

static void start(Eye *e) {
    e->before=e->last=read_view(e);
    e->first=e->previous=e->last_change=e->max_gap=0;
    e->count=0;
}

static int sample(Eye *e,uint64_t sent) {
    XImage *im=read_view(e);
    uint64_t t=now_us()-sent;
    if (t-e->previous>e->max_gap) e->max_gap=t-e->previous;
    e->previous=t;
    if (!e->first && diff(im,e->before,MIN_DELTA)==MIN_DELTA) e->first=t;
    int changed=diff(im,e->last,MIN_DELTA);
    if (changed) e->last_change=t;
    if (e->before!=e->last) XDestroyImage(e->last);
    e->last=im;
    e->count++;
    return changed==MIN_DELTA;
}

static void release(Eye *e) {
    if (e->last!=e->before) XDestroyImage(e->last);
    XDestroyImage(e->before);
}

static void queue_action(Display *d,int op,unsigned delay_ms) {
    int button=0,key=0,modifier=0;
    switch (op) {
        case 'r': key=114; break;
        case 'l': key=113; break;
        case 'u': key=111; break;
        case 'd': key=116; break;
        case 'i': button=4; break;
        case 'o': button=5; break;
        case 'a': key=68; break;
        case 'b': key=69; break;
        case 'f': key=41; break;
        case 'm': key=71; break;
        case 'v': key=72; break;
        case 'z': key=74; break;
        case 't': key=73; break;
        case 'R': key=76; break;
        case 'j': key=44; break;
        case 'k': key=45; break;
        case 'h': key=43; break;
        case 'e': key=41;modifier=50;break;
        case 'c': key=41;modifier=37;break;
        default: exit(5);
    }
    if (modifier && !XTestFakeKeyEvent(d,modifier,True,0)) exit(5);
    if (button) {
        if (!XTestFakeButtonEvent(d,button,True,delay_ms) || !XTestFakeButtonEvent(d,button,False,0))
            exit(5);
    } else if (!XTestFakeKeyEvent(d,key,True,delay_ms) || !XTestFakeKeyEvent(d,key,False,0))
        exit(5);
    if (modifier && !XTestFakeKeyEvent(d,modifier,False,0)) exit(5);
}

static void trigger(Display *d,int op) {
    queue_action(d,op,0);
    XFlush(d);
}

#include "eda_motion.h"

/* A separate callback diagnostic. The fit key is an application barrier,
 * deliberately excluded from the isolated raw observations above. */
static void pair_trial(Eye *root,Eye *dest,int direct) {
    char op,tail,cmd[32];
    unsigned delay;
    if (!fgets(cmd,sizeof(cmd),stdin) || sscanf(cmd,"%c %u %c",&op,&delay,&tail)!=2 ||
        !strchr("ioabr",op) || delay>50) exit(12);
    alarm(20);
    raw_start(root->d);
    if (!direct) raw_start(dest->d);
    queue_action(dest->d,op,0);
    queue_action(dest->d,op,delay);
    queue_action(dest->d,'f',120);
    XFlush(dest->d);
    if (getchar()!='.') exit(8);
    raw_end(root->d,"received");
    if (!direct) raw_end(dest->d,"injected");
    alarm(0);
}

static int limit_ok(Display *d,int w,int h) {
    return d && DefaultDepth(d,0)==24 && DisplayWidth(d,0)==w && DisplayHeight(d,0)==h;
}

int main(int argc,char **argv) {
    const char *inner=getenv("XB_EDA_DISPLAY"),*auth=getenv("XB_EDA_AUTHORITY");
    const char *outer=getenv("DISPLAY");
    int x,y;
    char extra;
    if (!allowed(outer,getenv("XB_TEST_DISPLAY")) ||
        !allowed(inner,getenv("XB_EDA_GUARD")) || !auth || !getenv("XB_EDA_ACTIVE") ||
        argc!=3 || sscanf(argv[1],"%d%c",&x,&extra)!=1 || x<0 || x>640 ||
        sscanf(argv[2],"%d%c",&y,&extra)!=1 || y<0 || y>280) return 2;
    if (!XInitThreads()) return 2;
    int direct=!strcmp(inner,outer);
    Eye dest={.x=x,.y=y,.d=XOpenDisplay(outer)},root={0};
    const int viewer_only=direct && getenv("XB_EDA_WINE_ONLY") && getenv("WINEPREFIX");
    if (viewer_only) {
        /* The application is on a different machine. Observe only this
         * viewer. Its input and image times share the same local clock. */
        if (!limit_ok(dest.d,1920,1080)) return 2;
        root.x=x;
        root.y=y;
    } else if (direct) {
        if (x || y || !limit_ok(dest.d,1280,800)) return 2;
    } else {
        const char *fixture=getenv("XB_EDA_NATIVE_FIXTURE");
        if ((!getenv("WINEPREFIX") && (!fixture || strcmp(fixture,"tiger"))) ||
            !limit_ok(dest.d,1920,1080)) return 2;
    }
    /* Keep input independent from synchronous XGetImage sampling. */
    Display *sender=XOpenDisplay(outer);
    if (!sender || setenv("XAUTHORITY",auth,1)) return 2;
    root.d=XOpenDisplay(inner);
    if (!limit_ok(root.d,viewer_only?1920:1280,viewer_only?1080:800)) return 2;
    setvbuf(stdout,NULL,_IONBF,0);
    setvbuf(stdin,NULL,_IONBF,0);
    XTestFakeMotionEvent(dest.d,0,x+680,y+393,0);
    XSync(dest.d,False);
    if (!direct && getenv("XB_EDA_NATIVE_FIXTURE") &&
        !strcmp(getenv("XB_EDA_NATIVE_FIXTURE"),"tiger")) {
        /* No window manager runs on the isolated outer Xvfb. FLTK needs a
         * real focus transition before it will forward keyboard shortcuts. */
        Window r,child,focused;
        int rx,ry,cx,cy,revert;
        unsigned buttons;
        if (!XQueryPointer(dest.d,DefaultRootWindow(dest.d),&r,&child,
                           &rx,&ry,&cx,&cy,&buttons) || !child ||
            rx!=x+680 || ry!=y+393 || buttons) return 15;
        XSetInputFocus(dest.d,child,RevertToPointerRoot,CurrentTime);
        XGetInputFocus(dest.d,&focused,&revert);
        if (focused!=child) return 15;
    }
    puts("ready");
    int op;
    while ((op=getchar())!=EOF) {
        if (op=='Z') { forget_refs(); continue; }
        if (op=='C') { remember(&root); continue; }
        if (op=='@') { motion(&root,&dest,sender,direct); continue; }
        if (op=='!') { pair_trial(&root,&dest,direct); continue; }
        if (op=='W' && direct && !viewer_only) { watch_motion(&root); continue; }
        if (op=='P' && direct) {
            alarm(30);
            raw_start(root.d);
            puts("armed");
            if (getchar()!='.') return 8;
            raw_end(root.d,"received");
            alarm(0);
            continue;
        }
        alarm(20);
        start(&root);
        if (!direct) {
            start(&dest);
            if (diff(root.before,dest.before,1)) return 7;
        }
        uint64_t sent=now_us(),next=sent;
        trigger(dest.d,op);
        int ack=0;
        for (;;) {
            if (!direct) sample(&dest,sent);
            sample(&root,sent);
            struct pollfd fd={.fd=0,.events=POLLIN};
            uint64_t t=now_us();
            if (!ack && poll(&fd,1,0)>0) {
                if (getchar()!='.') return 8;
                ack=1;
            }
            Eye *shown=direct?&root:&dest;
            uint64_t last=shown->last_change>root.last_change?shown->last_change:root.last_change;
            if (ack && t-sent>=450000 && t-sent>=last+200000 &&
                !diff(root.last,shown->last,1)) break;
            if (t-sent>12000000) return 9;
            next+=STEP_US;
            if (t>=next) next=t+1000;
            struct timespec ts={.tv_sec=next/1000000,.tv_nsec=(next%1000000)*1000};
            clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
        }
        Eye *shown=direct?&root:&dest;
        int pixels=diff(shown->before,shown->last,W*H);
        printf("%c %"PRIu64" %"PRIu64" %"PRIu64" %"PRIu64" %"PRIu64" %d %d\n",
               op,root.first,shown->first,root.last_change,shown->last_change,
               shown->max_gap,pixels,shown->count);
        release(&root);
        if (!direct) release(&dest);
        alarm(0);
    }
    forget_refs();
    XCloseDisplay(sender);
    XCloseDisplay(root.d);
    XCloseDisplay(dest.d);
    return 0;
}
