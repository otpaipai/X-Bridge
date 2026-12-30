/* Private X11 stimulus and independent viewer-side input marker. Only emit
 * row numbers and CLOCK_MONOTONIC timestamps. Do not persist source pixels. */
#define _DEFAULT_SOURCE
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <X11/extensions/XShm.h>
#include <X11/extensions/XTest.h>
#include <inttypes.h>
#include <png.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/shm.h>
#include <time.h>
#include <unistd.h>

enum { W=3440, H=1440, X=181, Y=120, WIDTH=3250, HEIGHT=1125, EXTRA=768 };

static uint64_t now_us(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) exit(3);
    return (uint64_t)t.tv_sec*1000000 + t.tv_nsec/1000;
}

static void keys(Display *d, int x, int y, int count) {
    if (!getenv("WINEPREFIX") || DisplayWidth(d,0)!=3840 || DisplayHeight(d,0)!=1760)
        exit(4);
    for (int i=1; i<=count; i++) {
        unsigned long want=i%2 ? 0x19c6d4 : 0xfe6703;
        KeyCode code=XKeysymToKeycode(d,i%2 ? XK_Right : XK_Left);
        uint64_t start=now_us();
        XTestFakeKeyEvent(d,code,True,0);
        XTestFakeKeyEvent(d,code,False,0);
        XFlush(d);
        for (;;) {
            XImage *im=XGetImage(d,DefaultRootWindow(d),x+X+6,y+Y+6,1,1,AllPlanes,ZPixmap);
            if (!im) exit(5);
            unsigned long got=XGetPixel(im,0,0)&0xffffffu;
            XDestroyImage(im);
            if (got==want) break;
            if (now_us()-start>2000000) exit(6);
            usleep(1000);
        }
        printf("%d,%" PRIu64 ",%" PRIu64 "\n",i,start,now_us());
        usleep(24000);
    }
}

static XImage *allocate(Display *d, int w, int h, XShmSegmentInfo *s) {
    XImage *im=XShmCreateImage(d,DefaultVisual(d,0),24,ZPixmap,NULL,s,w,h);
    if (!im || im->bits_per_pixel!=32 || im->byte_order!=LSBFirst ||
        im->bytes_per_line!=4*w) exit(7);
    s->shmid=shmget(IPC_PRIVATE,h*im->bytes_per_line,IPC_CREAT|0600);
    if (s->shmid<0) exit(8);
    s->shmaddr=shmat(s->shmid,NULL,0);
    /* Linux allows another attach after IPC_RMID until the last detach. */
    if (shmctl(s->shmid,IPC_RMID,NULL)<0 || s->shmaddr==(void *)-1) exit(9);
    im->data=s->shmaddr;
    s->readOnly=True;
    if (!XShmAttach(d,s)) exit(10);
    XSync(d,False);
    return im;
}

static void source(const char *file, XImage *slide, XImage *full) {
    /* Optional local 3250-wide PNG. Only this viewport is used for
     * horizontal motion. Default to a deterministic synthetic pattern. */
    uint32_t *p=NULL;
    if (file) {
        png_image image={.version=PNG_IMAGE_VERSION};
        if (!png_image_begin_read_from_file(&image,file) || image.width!=WIDTH ||
            image.height<HEIGHT || image.height>8192) exit(11);
        image.format=PNG_FORMAT_BGRA;
        p=malloc(PNG_IMAGE_SIZE(image));
        if (!p || !png_image_finish_read(&image,NULL,p,0,NULL)) exit(12);
        png_image_free(&image);
    }
    for (int y=0; y<HEIGHT; y++) {
        uint32_t *row=(uint32_t *)slide->data+y*(WIDTH+EXTRA);
        for (int x=0; x<WIDTH; x++) {
            unsigned tag=(x/9+3*(y/29))%7;
            unsigned rgb=(y%11==0 || x%29==0) ? 0xffcf30u :
                ((x+y)%5==0 ? 0 : (tag+1)*0x196f27u);
            row[x]=(p ? p[y*WIDTH+x] : rgb)&0xffffffu;
        }
        memcpy(row+WIDTH,row,EXTRA*4);
        memcpy(full->data+4*((Y+y)*W+X),row,WIDTH*4);
    }
    free(p);
}

static void zoom(XImage *out, XImage *slide, int step) {
    int n=step%40;
    if (n>20) n=40-n;
    int denom=100+n*4, idx[WIDTH];
    for (int j=0; j<WIDTH; j++) idx[j]=WIDTH/2+(j-WIDTH/2)*100/denom;
    for (int k=0; k<HEIGHT; k++) {
        uint32_t *to=(uint32_t *)out->data+k*WIDTH;
        int row=HEIGHT/2+(k-HEIGHT/2)*100/denom;
        uint32_t *from=(uint32_t *)slide->data+row*(WIDTH+EXTRA);
        for (int j=0; j<WIDTH; j++) to[j]=from[idx[j]];
    }
}

static void run(Display *d, const char *file) {
    if (DefaultDepth(d,0)!=24 || DisplayWidth(d,0)!=W || DisplayHeight(d,0)!=H) exit(13);
    XShmSegmentInfo s[3];
    XImage *full=allocate(d,W,H,&s[0]);
    XImage *slide=allocate(d,WIDTH+EXTRA,HEIGHT,&s[1]);
    XImage *scale=allocate(d,WIDTH,HEIGHT,&s[2]);
    source(file,slide,full);
    Window top=XCreateSimpleWindow(d,DefaultRootWindow(d),0,0,W,H,0,0,0);
    Atom fs=XInternAtom(d,"_NET_WM_STATE_FULLSCREEN",False);
    XStoreName(d,top,"Layout Test");
    XChangeProperty(d,top,XInternAtom(d,"_NET_WM_STATE",False),XA_ATOM,32,
                    PropModeReplace,(unsigned char *)&fs,1);
    XMapRaised(d,top);
    XSync(d,False);
    usleep(650000);
    Window win=XCreateSimpleWindow(d,top,0,0,W,H,0,0,0);
    XMapRaised(d,win);
    GC gc=XCreateGC(d,win,0,NULL);
    XSetGraphicsExposures(d,gc,False);
    Pixmap pic=XCreatePixmap(d,win,WIDTH+EXTRA,HEIGHT,24);
    Pixmap buf=XCreatePixmap(d,win,WIDTH,HEIGHT,24);
    XShmPutImage(d,pic,gc,slide,0,0,0,0,WIDTH+EXTRA,HEIGHT,False);
    XShmPutImage(d,win,gc,full,0,0,0,0,W,H,False);
    XSync(d,False);
    puts("ready");
    fflush(stdout);
    char op;
    int count, period;
    while (scanf(" %c%d%d",&op,&count,&period)==3) {
        if (count<1 || count>1024 || period<0 || period>1000000) exit(14);
        XShmPutImage(d,win,gc,full,0,0,0,0,W,H,False);
        if (op=='k') {
            XSelectInput(d,win,KeyPressMask);
            XSetInputFocus(d,win,RevertToParent,CurrentTime);
        }
        XSync(d,False);
        usleep(700000);
        uint64_t due=now_us()+1000;
        for (int i=1; i<=count; i++) {
            struct timespec t={.tv_sec=due/1000000,.tv_nsec=(due%1000000)*1000};
            if (period) clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&t,NULL);
            if (op=='k') {
                XEvent ev;
                XWindowEvent(d,win,KeyPressMask,&ev);
                if (XLookupKeysym(&ev.xkey,0)!=(i%2 ? XK_Right : XK_Left)) exit(15);
            }
            uint64_t pre=now_us();
            int off=i*16%(EXTRA*2);
            if (off>EXTRA) off=EXTRA*2-off;
            if (op=='Z') zoom(scale,slide,i);
            uint64_t start=now_us();
            if (op=='x') {
                XCopyArea(d,win,win,gc,X+16,Y,WIDTH-16,HEIGHT,X,Y);
                XCopyArea(d,pic,win,gc,(i-1)*16%WIDTH,0,16,HEIGHT,X+WIDTH-16,Y);
            } else {
                if (op=='k') off=(i%2)*640;
                else if (op=='Z') off=0;
                else if (op!='m') exit(16);
                XShmPutImage(d,buf,gc,op=='Z' ? scale : slide,off,0,0,0,WIDTH,HEIGHT,False);
                if (op=='k') {
                    XSetForeground(d,gc,i%2 ? 0x19c6d4 : 0xfe6703);
                    XFillRectangle(d,buf,gc,0,0,12,12);
                }
                XCopyArea(d,buf,win,gc,0,0,WIDTH,HEIGHT,X,Y);
            }
            XSync(d,False);
            uint64_t end=now_us();
            printf("%c,%d,%" PRIu64 ",%" PRIu64 ",%" PRIu64 "\n",op,i,pre,start,end);
            due+=period;
            if (end>due) due=end;
        }
        puts("end");
        fflush(stdout);
    }
    for (int i=0; i<3; i++) {
        XShmDetach(d,&s[i]);
        shmdt(s[i].shmaddr);
    }
}

int main(int argc,char **argv) {
    const char *name=getenv("DISPLAY"), *owned=getenv("XB_TEST_DISPLAY");
    unsigned display;
    char end;
    if (!name || !owned || strcmp(name,owned) || !getenv("XAUTHORITY") ||
        sscanf(name,":%u%c",&display,&end)!=1 || display>=65536) return 1;
    Display *d=XOpenDisplay(name);
    if (!d) return 2;
    if (argc==5 && !strcmp(argv[1],"keys")) keys(d,atoi(argv[2]),atoi(argv[3]),atoi(argv[4]));
    else if (argc<=2) run(d,argc==2 ? argv[1] : NULL);
    else return 1;
    XCloseDisplay(d);
    return 0;
}
