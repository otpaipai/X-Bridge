/* Draw only into a synthetic test window, inside a private XFCE display. */
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { W=1280,H=800 };
int main(void)
{
    const char *display=getenv("DISPLAY"),*owned=getenv("XB_TEST_DISPLAY");
    unsigned number;
    char tail;
    if (!display || !owned || strcmp(display,owned) || !getenv("XAUTHORITY")
        || sscanf(display,":%u%c",&number,&tail)!=1 || number>=65536)
        return 2;
    Display *d=XOpenDisplay(display);
    if (!d || DisplayWidth(d,0)!=W || DisplayHeight(d,0)!=H || DefaultDepth(d,0)!=24)
        return 3;
    Window root=DefaultRootWindow(d);
    XSetWindowAttributes attrs={.override_redirect=True,.background_pixel=0x1f2437};
    Window w=XCreateWindow(d,root,0,0,W,H,0,CopyFromParent,InputOutput,CopyFromParent,
                            CWOverrideRedirect|CWBackPixel,&attrs);
    XStoreName(d,w,"XB test rectangles");
    GC gc=XCreateGC(d,w,0,NULL);
    XSetGraphicsExposures(d,gc,False);
    XMapRaised(d,w);
    if (getenv("XB_TEST_FOCUS")) XSetInputFocus(d,w,RevertToPointerRoot,CurrentTime);
    for (int y=0;y<H;y+=16) {
        XSetForeground(d,gc,0x203245+y*0x000501);
        XFillRectangle(d,w,gc,0,y,W,1);
    }
    for (int x=0;x<W;x+=21) {
        XSetForeground(d,gc,0x513c2b+x*0x000403);
        XFillRectangle(d,w,gc,x,0,1,H);
    }
    Pixmap saved=XCreatePixmap(d,w,200,168,24);
    for (int y=0;y<168;++y){
        XSetForeground(d,gc,0x35806c+y*0x050103);
        XFillRectangle(d,saved,gc,0,y,200,1);
    }
    Cursor pointer[5]={None};
    if (getenv("XB_TEST_CURSORS")) {
        /* Avoid animated theme substitution. 1 and 2 are different cursor
         * objects with the same appearance, 3 changes only color, then
         * 4 changes only the hotspot. */
        char bits[32];
        memset(bits,0xff,sizeof(bits));
        XColor white={.red=65535,.green=65535,.blue=65535},black={0};
        for (int i=0;i<5;i++) {
            int large=i!=0;
            Pixmap mask=XCreateBitmapFromData(d,w,bits,9+4*large,11+4*large);
            pointer[i]=XCreatePixmapCursor(d,mask,mask,i>=3?&black:&white,&black,
                                            4+large+(i==4),5+large);
            XFreePixmap(d,mask);
        }
    }
    XSync(d,False);
    puts("ready");
    fflush(stdout);
    unsigned index=0;
    for (int c;(c=getchar())!=EOF;) {
        index++;
        unsigned color=(0x361581+index*0x137aa3)&0xffffff;
        XSetForeground(d,gc,color);
        switch(c) {
        case '0':
        case '1':
        case '2':
        case '3':
        case '4':
            if (!pointer[c-'0']) return 5;
            XDefineCursor(d,w,pointer[c-'0']);
            break;
        case 'p':  /* Opposite ends of the same scanline, last row and column. */
            XDrawPoint(d,w,gc,0,0);
            XDrawPoint(d,w,gc,W-1,H-1);
            XDrawPoint(d,w,gc,55,241);
            XDrawPoint(d,w,gc,W-56,241);
            break;
        case 'x': { /* Repeated XOR cancels, including a negative delta. */
            XPoint points[]={{23,49},{450,301},{0,0},{-380,-79}};
            XSetFunction(d,gc,GXxor);
            XDrawPoints(d,w,gc,points,4,CoordModePrevious);
            XSetFunction(d,gc,GXcopy);
            break;
        }
        case 'j': { /* Logic on the red channel only. */
            XPoint points[]={{42,75},{83,511},{192,733},{W-1,0}};
            XSetPlaneMask(d,gc,0xff0000);
            XDrawPoints(d,w,gc,points,4,CoordModeOrigin);
            XSetPlaneMask(d,gc,AllPlanes);
            break;
        }
        case 'e': { /* One outside the GC clip. The entire request falls back. */
            XRectangle box={40,42,230,157};
            XPoint points[]={{48,46},{99,86},{270,88}};
            XSetClipRectangles(d,gc,0,0,&box,1,Unsorted);
            XDrawPoints(d,w,gc,points,3,CoordModeOrigin);
            XSetClipMask(d,gc,None);
            break;
        }
        case 'g': { /* Fill style outside the proven subset. */
            XPoint points[]={{85,41},{174,156}};
            XSetTile(d,gc,saved);
            XSetFillStyle(d,gc,FillTiled);
            XDrawPoints(d,w,gc,points,2,CoordModeOrigin);
            XSetFillStyle(d,gc,FillSolid);
            break;
        }
        case 'v':
        case 'h': { /* Bounded fast path and the very next request size. */
            XPoint points[257];
            for (int i=0;i<257;i++)
                points[i]=(XPoint){87+(i*29)%267,217+(i*61)%213};
            XDrawPoints(d,w,gc,points,c=='v'?256:257,CoordModeOrigin);
            break;
        }
        case 'b':
            XFillRectangle(d,w,gc,617,376,29,17);
            break;
        case 'l':
            XSetFunction(d,gc,GXxor);
            XDrawLine(d,w,gc,890,579,391,257);
            XDrawLine(d,w,gc,557,523,781,302);
            XSetFunction(d,gc,GXcopy);
            break;
        case 'c':
            XCopyArea(d,w,w,gc,240,165,644,389,284,187);
            XCopyArea(d,saved,w,gc,8,19,161,125,607,374);
            break;
        case 't':
            XDrawString(d,w,gc,553,389,"X-Bridge 09876",14);
            break;
        case 'r':
            XFillRectangle(d,w,gc,W-83,H-37,83,37);
            break;
        case 'a':
            for (int j=0;j<150;++j)
                XFillRectangle(d,w,gc,45*j%1240,61*j%760,3,7);
            break;
        case 'm':
            XFillRectangle(d,w,gc,0,0,W,H);
            break;
        case 'q':
            XCloseDisplay(d);
            return 0;
        default:
            return 5;
        }
        XSync(d,False);
        puts("drawn");
        fflush(stdout);
    }
    XCloseDisplay(d);
    return 0;
}
