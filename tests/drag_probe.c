/* Follow the existing scene.c marker in a single row. Only operate on
 * explicit, authenticated test displays. Never write pixels to disk. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>
#include <X11/keysym.h>
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static uint64_t micros(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(2);
    return (uint64_t)t.tv_sec*1000000 + t.tv_nsec/1000;
}

static void until(uint64_t when) {
    struct timespec t = { when/1000000, (when%1000000)*1000 };
    int result;
    do result=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&t,NULL);
    while (result==EINTR);
    if (result) exit(2);
}

static int number(const char *value,int low,int high) {
    char extra;
    int n;
    if (!value || sscanf(value,"%d%c",&n,&extra)!=1 || n<low || n>high) exit(2);
    return n;
}

/* Compare a second, unmarked part of the window on the very same
 * XGetImage sample. The reference is learned at rest. Exclude the first
 * 128 columns, which include the coloured square and recently exposed
 * margins. Record positions and counts only, never the reference itself. */
enum { MAX_W = 3840+384, BODY_OFFSET = 128-20, BODY_LEN = 384 };

static int locate_body(const uint32_t *row,int width,const uint32_t *pattern,
                       int *matches) {
    int pos=-1;
    *matches=0;
    for (int i=BODY_OFFSET;i<=width-BODY_LEN;i++) {
        if (row[i]==pattern[0] && row[i+BODY_LEN-1]==pattern[BODY_LEN-1] &&
            memcmp(row+i,pattern,BODY_LEN*sizeof(*row))==0) {
            (*matches)++;
            pos=i-BODY_OFFSET;
        }
    }
    return *matches==1 ? pos : -1;
}

static int watch(Display *d,int y,int body) {
    int w=DisplayWidth(d,0);
    struct pollfd stop = { .fd=0, .events=POLLIN };
    uint64_t due=micros(), deadline=due+155000000;
    int first=1;
    uint32_t row[MAX_W],pattern[BODY_LEN];
    if (w>MAX_W) return 3;
    puts(body ? "before_us,seen_us,center,pixels,body,patterns,inside,left_extra,right_extra"
              : "before_us,seen_us,center,pixels");
    while (poll(&stop,1,0)==0) {
        uint64_t before=micros();
        if (before>=deadline) return 5;
        XImage *img=XGetImage(d,DefaultRootWindow(d),0,y,w,1,0xffffff,ZPixmap);
        uint64_t seen=micros();
        if (!img || img->red_mask!=0xff0000 || img->green_mask!=0xff00 ||
            img->blue_mask!=255 || img->byte_order!=LSBFirst || img->bits_per_pixel!=32)
            return 3;
        int left=-1, right=-1, hits=0;
        for (int i=0;i<w;i++) {
            uint32_t pixel;
            memcpy(&pixel,img->data+4*i,4);
            row[i]=pixel&0xffffff;
            if (row[i]==0xef497d) {
                if (left<0) left=i;
                right=i;
                hits++;
            }
        }
        XDestroyImage(img);
        int center=hits==7 && right-left==6 ? left+3 : -1;
        if (body) {
            if (first) {
                if (center<0 || center+BODY_OFFSET+BODY_LEN>w) return 4;
                memcpy(pattern,row+center+BODY_OFFSET,sizeof(pattern));
            }
            int matches, inside=0, prior=0, after=0;
            int x=locate_body(row,w,pattern,&matches);
            if (first && x!=center) return 4;
            if (x>=0) {
                for (int i=left;i<=right && i>=0;i++) {
                    if (row[i]!=0xef497d) continue;
                    if (i<x-3) prior++;
                    else if (i>x+3) after++;
                    else inside++;
                }
            }
            printf("%"PRIu64",%"PRIu64",%d,%d,%d,%d,%d,%d,%d\n",
                   before,seen,center,hits,x,matches,inside,prior,after);
        } else {
            printf("%"PRIu64",%"PRIu64",%d,%d\n", before,seen,center,hits);
        }
        if (first) {
            if (center<0) return 4;
            fputs("ready\n",stderr);
            first=0;
        }
        due+=1000;
        if (due<seen) due=seen+1000;
        until(due);
    }
    return first ? 6 : 0;
}

static void motion(Display *d,int x,int y) {
    if (!XTestFakeMotionEvent(d,0,x,y,0)) exit(7);
    XSync(d,False);
}

static int drag(Display *d,int x,int y,int period,int width,int align) {
    int path[20000],n=0,v=0;
    while (scanf("%d",&v)==1) {
        if (align && v==-1) break;
        if (v<0 || v>=width/2 || x+v>=DisplayWidth(d,0) ||
            n>=(int)(sizeof(path)/sizeof(path[0]))) return 2;
        path[n++]=v;
    }
    if ((align ? (v!=-1 || period!=16000 || n<96) : !feof(stdin)) ||
        !n || (uint64_t)n*period>140000000) return 2;
    motion(d,x,y);
    until(micros()+120000);
    XTestFakeButtonEvent(d,1,True,0);
    XSync(d,False);
    until(micros()+160000);
    puts("serial,dx,scheduled_us,sent_us,done_us");
    uint64_t due=micros()+10000;
    for (int i=0;i<n;i++) {
        until(due);
        uint64_t start=micros();
        motion(d,x+path[i],y);
        printf("%d,%d,%"PRIu64",%"PRIu64",%"PRIu64"\n", i,path[i],due,start,micros());
        due+=period;
        if (align && i==48) {
            /* One change of phase during warmup. The parent selects the
             * target using the last real publication times in this epoch. */
            fputs("phase\n",stderr);
            int phase=0;
            if (scanf("%d",&phase)!=1 || phase<0 || phase>=period) {
                XTestFakeButtonEvent(d,1,False,0);
                XSync(d,False);
                return 8;
            }
            due+=((uint64_t)phase+period-due%period)%period;
        }
    }
    /* Let the last move reach the remote window manager before release. */
    until(micros()+300000);
    XTestFakeButtonEvent(d,1,False,0);
    XSync(d,False);
    return 0;
}

int main(int argc,char **argv) {
    const char *name=getenv("DISPLAY"), *guard=getenv("XB_TEST_DISPLAY");
    if (argc<3 || !name || !guard || strcmp(name,guard) || name[0]!=':' ||
        !getenv("XAUTHORITY")) return 2;
    number(name+1,300,2999);
    int w=number(argv[2],1920,3840);
    if (w!=1920 && w!=2560 && w!=3840) return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DefaultDepth(d,0)!=24) return 3;
    int outer=getenv("WINEPREFIX")!=NULL, height=w*9/16+(outer?256:0);
    if (DisplayWidth(d,0)!=w+(outer?384:0) || DisplayHeight(d,0)!=height) return 3;
    int result=2;
    if (argc==4 && (!strcmp(argv[1],"watch") || !strcmp(argv[1],"body"))) {
        result=watch(d,number(argv[3],0,height-1),!strcmp(argv[1],"body"));
    } else if (outer && argc==6 && (!strcmp(argv[1],"drive") || !strcmp(argv[1],"align"))) {
        result=drag(d,number(argv[3],1,w+383),number(argv[4],1,height-1),
                    number(argv[5],8000,100000),w,!strcmp(argv[1],"align"));
    } else if (outer && argc==3 && !strcmp(argv[1],"close")) {
        KeyCode alt=XKeysymToKeycode(d,XK_Alt_L), f4=XKeysymToKeycode(d,XK_F4);
        XTestFakeKeyEvent(d,alt,True,20);
        XTestFakeKeyEvent(d,f4,True,20);
        XTestFakeKeyEvent(d,f4,False,20);
        XTestFakeKeyEvent(d,alt,False,20);
        XSync(d,False);
        result=0;
    }
    XCloseDisplay(d);
    return result;
}
