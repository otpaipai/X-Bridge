// Synthetic owner for partial INCR reads and hostile or unresponsive sources.
// Use a private high-numbered X server only. Never look at existing data.
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    const char *name=getenv("DISPLAY"), *owned=getenv("XB_TEST_DISPLAY");
    unsigned n=0;
    char tail;
    if (argc!=2 || !name || !owned || strcmp(name,owned) || !getenv("XAUTHORITY") ||
        sscanf(name,":%u%c",&n,&tail)!=1 || n>=65536) return 2;
    Display *d=XOpenDisplay(name);
    if (!d) return 3;
    Window w=XCreateSimpleWindow(d,DefaultRootWindow(d),0,0,1,1,0,0,0);
    Atom sel=XInternAtom(d,"CLIPBOARD",False), targets=XInternAtom(d,"TARGETS",False),
         utf=XInternAtom(d,"UTF8_STRING",False), incr=XInternAtom(d,"INCR",False);
    XSetSelectionOwner(d,sel,w,CurrentTime);
    if (XGetSelectionOwner(d,sel)!=w) return 4;
    puts("ready");
    fflush(stdout);
    Window receiver=None;
    Atom prop=None;
    int count=0;
    unsigned char data[32768];
    memset(data,'a',sizeof(data));
    while (1) {
        XEvent e;
        XNextEvent(d,&e);
        if (e.type==SelectionClear) return 0;
        if (e.type==PropertyNotify && e.xproperty.window==receiver && e.xproperty.atom==prop &&
            e.xproperty.state==PropertyDelete) {
            int send=count<(!strcmp(argv[1],"overflow")?33:32);
            XChangeProperty(d,receiver,prop,utf,8,PropModeReplace,data,send?sizeof(data):0);
            ++count;
            if (!send) receiver=None;
        }
        if (e.type!=SelectionRequest || !strcmp(argv[1],"silent")) continue;
        XSelectionRequestEvent r=e.xselectionrequest;
        XEvent reply={0};
        reply.xselection=(XSelectionEvent){SelectionNotify,0,True,d,r.requestor,
                                           r.selection,r.target,r.property,r.time};
        if (r.target==targets) {
            Atom offered[2]={targets,utf};
            if (!strcmp(argv[1],"latin")) offered[1]=XA_STRING;
            if (!strcmp(argv[1],"image")) offered[1]=XA_PIXMAP;
            XChangeProperty(d,r.requestor,r.property,XA_ATOM,32,PropModeReplace,
                            (unsigned char *)offered,2);
        } else if (r.target==XA_STRING) {
            XChangeProperty(d,r.requestor,r.property,XA_STRING,8,PropModeReplace,
                            (unsigned char *)"caf\xe9",4);
        } else if (r.target==utf && !strcmp(argv[1],"bad")) {
            XChangeProperty(d,r.requestor,r.property,utf,8,PropModeReplace,
                            (unsigned char *)"\xff",1);
        } else if (r.target==utf && !strcmp(argv[1],"null")) {
            XChangeProperty(d,r.requestor,r.property,utf,8,PropModeReplace,
                            (unsigned char *)"A\0B",3);
        } else if (r.target==utf) {
            // Deliberately send a low estimate. The receiver must check each chunk.
            unsigned long size=1;
            receiver=r.requestor;
            prop=r.property;
            count=0;
            XSelectInput(d,receiver,PropertyChangeMask);
            XChangeProperty(d,receiver,prop,incr,32,PropModeReplace,(unsigned char *)&size,1);
        } else reply.xselection.property=None;
        XSendEvent(d,r.requestor,False,0,&reply);
        XFlush(d);
    }
}
