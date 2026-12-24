// XTEST actions on the isolated viewer test display only.
#include <X11/Xlib.h>
#include <X11/extensions/XTest.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(void) {
    const char *name=getenv("DISPLAY"), *owned=getenv("XB_TEST_DISPLAY");
    unsigned n=0;
    char rest;
    if (!getenv("WINEPREFIX") || !name || !owned || strcmp(owned,name) ||
        sscanf(name,":%u%c",&n,&rest)!=1 || n<300 || n>=3000) return 2;
    Display *d=XOpenDisplay(name);
    if (!d || DisplayWidth(d,0)!=1920 || DisplayHeight(d,0)!=1080) return 3;
    int a,b;
    char type;
    while (scanf(" %c %d %d",&type,&a,&b)==3) {
        if (type=='m') XTestFakeMotionEvent(d,0,a,b,10);
        else if (type=='b') XTestFakeButtonEvent(d,a,b,30);
        else if (type=='k') XTestFakeKeyEvent(d,a,b,30);
        // The latency fixture times these from before creating the process.
        else if (type=='B') XTestFakeButtonEvent(d,a,b,0);
        else if (type=='K') XTestFakeKeyEvent(d,a,b,0);
        else return 4;
    }
    XSync(d,False);
    XCloseDisplay(d);
    return 0;
}
