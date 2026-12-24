/* Part of eda_probe.c. Keep settled reference images in the probe only.
 * No sampled colors, coordinates, screenshots or hashes go into the logs. */
#include <X11/extensions/XInput2.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>

enum { MAX_REFS=12, MAX_STEPS=128, MAX_CHANGES=6000 };
static XImage *references[MAX_REFS];
static int nrefs;

static int identify(XImage *im) {
    for (int i=0;i<nrefs;++i)
        if (!diff(im,references[i],1)) return i+1;
    return 0;
}

static void forget_refs(void) {
    while (nrefs>0) {
        --nrefs;
        XDestroyImage(references[nrefs]);
    }
}

static void remember(Eye *root) {
    XImage *im=read_view(root);
    int id=identify(im);
    if (!id) {
        if (nrefs==MAX_REFS) exit(10);
        references[nrefs++]=im;
        id=nrefs;
    } else XDestroyImage(im);
    printf("ref %d\n",id);
}

typedef struct {
    int count,initial,current;
    struct { uint64_t at; int significant,id; } entries[MAX_CHANGES];
} Trace;

static void observe(Eye *eye,Trace *trace,uint64_t origin) {
    int significant=sample(eye,origin);
    if (eye->last_change!=eye->previous) return;
    int id=identify(eye->last);
    if (id!=trace->current || significant) {
        if (trace->count>=MAX_CHANGES) exit(11);
        int i=trace->count++;
        trace->entries[i].at=eye->previous;
        trace->entries[i].id=id;
        trace->entries[i].significant=significant;
    }
    trace->current=id;
}

static void report_trace(const char *label,const Trace *trace,const Eye *eye) {
    printf("%s %d %d %d %"PRIu64" %"PRIu64" %d\n",label,trace->initial,trace->current,
           eye->count,eye->max_gap,eye->last_change,trace->count);
    for (int i=0;i<trace->count;++i)
        printf("%"PRIu64" %d %d\n",trace->entries[i].at,trace->entries[i].significant,
               trace->entries[i].id);
}

/* Observe just the generated test actions in these authenticated, disposable
 * displays. Never select on a login display. Ignore every unrelated detail. */
static void raw_start(Display *d) {
    int major=2,minor=1;
    unsigned char bits[XIMaskLen(XI_RawButtonRelease)]={0};
    XIEventMask mask={XIAllMasterDevices,sizeof(bits),bits};
    if (XIQueryVersion(d,&major,&minor)!=Success) exit(13);
    XISetMask(bits,XI_RawKeyPress);
    XISetMask(bits,XI_RawKeyRelease);
    XISetMask(bits,XI_RawButtonPress);
    XISetMask(bits,XI_RawButtonRelease);
    if (XISelectEvents(d,DefaultRootWindow(d),&mask,1)!=Success) exit(13);
    XSync(d,True);
}

static void raw_end(Display *d,const char *label) {
    XIEventMask mask={XIAllMasterDevices,0,NULL};
    int xi,ev,err;
    if (!XQueryExtension(d,"XInputExtension",&xi,&ev,&err) ||
        XISelectEvents(d,DefaultRootWindow(d),&mask,1)!=Success) exit(13);
    XSync(d,False);
    printf("%s ",label);
    uint32_t stamps[2*MAX_STEPS];
    int used=0;
    while (XPending(d)) {
        XEvent event;
        XNextEvent(d,&event);
        if (event.type!=GenericEvent || event.xcookie.extension!=xi ||
            !XGetEventData(d,&event.xcookie)) continue;
        XIRawEvent *e=(XIRawEvent *)event.xcookie.data;
        char ch=0;
        if (e->evtype==XI_RawButtonPress || e->evtype==XI_RawButtonRelease) {
            if (e->detail==4) ch='i';
            if (e->detail==5) ch='o';
            if (e->detail==6) ch='h';
            if (e->detail==7) ch='j';
        } else if (e->evtype==XI_RawKeyPress || e->evtype==XI_RawKeyRelease) {
            switch (e->detail) {
            case 68: ch='a'; break;
            case 69: ch='b'; break;
            case 111: ch='u'; break;
            case 113: ch='l'; break;
            case 114: ch='r'; break;
            case 116: ch='d'; break;
            }
        }
        if (ch) {
            if (used>=2*MAX_STEPS) exit(13);
            stamps[used++]=(uint32_t)e->time;
            putchar((e->evtype==XI_RawKeyRelease || e->evtype==XI_RawButtonRelease)
                     ? ch-'a'+'A' : ch);
        }
        XFreeEventData(d,&event.xcookie);
    }
    printf("\n%s_ms",label);
    for (int i=0;i<used;i++) printf(" %"PRIu32,stamps[i]-stamps[0]);
    putchar('\n');
}

typedef struct {
    Display *d;
    const char *ops;
    uint64_t origin,period,sent[MAX_STEPS];
    atomic_int done;
} Schedule;

static void *send_loop(void *arg) {
    Schedule *s=arg;
    uint64_t due=s->origin;
    for (int i=0;s->ops[i];++i) {
        struct timespec ts={.tv_sec=due/1000000,.tv_nsec=(due%1000000)*1000};
        int rc;
        do {
            rc=clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
        } while (rc==EINTR);
        if (rc) exit(3);
        s->sent[i]=now_us()-s->origin;
        trigger(s->d,s->ops[i]);
        XSync(s->d,False);
        /* Never inject a catch-up burst after local scheduling stalls.
         * Record the actual send clock and the XInput clocks separately. */
        due+=s->period;
        uint64_t earliest=now_us()+s->period/2;
        if (due<earliest) due=earliest;
    }
    atomic_store(&s->done,1);
    return NULL;
}

static void motion(Eye *root,Eye *dest,Display *sender,int direct) {
    char cmd[192],ops[MAX_STEPS+1],tail;
    unsigned period;
    if (!fgets(cmd,sizeof(cmd),stdin) || sscanf(cmd,"%u %128s %c",&period,ops,&tail)!=2 ||
        period<12000 || period>200000 || strspn(ops,"rludioab")!=strlen(ops) || !nrefs) exit(12);
    int n=(int)strlen(ops);
    Trace source={0},remote={0};
    alarm(52);
    raw_start(root->d);
    if (!direct) raw_start(dest->d);
    start(root);
    if (!direct) {
        start(dest);
        if (diff(root->before,dest->before,1)) exit(7);
    }
    source.current=source.initial=remote.current=remote.initial=identify(root->before);
    uint64_t origin=now_us(),next=origin,ack=0;
    Schedule s={.d=sender,.ops=ops,.origin=origin,.period=period};
    atomic_init(&s.done,0);
    pthread_t writer;
    if (pthread_create(&writer,NULL,send_loop,&s)) exit(14);
    for (;;) {
        uint64_t t=now_us();
        if (t>=next) {
            if (!direct) observe(dest,&remote,origin);
            observe(root,&source,origin);
            next+=STEP_US;
            if (next<=t) next=t+STEP_US;
        }
        struct pollfd fd={.fd=0,.events=POLLIN};
        int done=atomic_load(&s.done);
        if (!ack && done && poll(&fd,1,0)>0) {
            if (getchar()!='.') exit(8);
            ack=now_us()-origin;
        }
        Eye *shown=direct?root:dest;
        uint64_t last=shown->last_change>root->last_change?shown->last_change:root->last_change;
        t=now_us();
        if (ack && t-origin>=ack+450000 && t-origin>=last+200000 &&
            !diff(root->last,shown->last,1)) break;
        if (done && t-origin>s.sent[n-1]+18000000) exit(9);
        if (t<next) {
            struct timespec ts={.tv_sec=next/1000000,.tv_nsec=(next%1000000)*1000};
            clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
        }
    }
    if (pthread_join(writer,NULL)) exit(14);
    raw_end(root->d,"received");
    if (!direct) raw_end(dest->d,"injected");
    printf("sent %"PRIu64,ack);
    for (int i=0;i<n;++i) printf(" %"PRIu64,s.sent[i]);
    putchar('\n');
    report_trace("source",&source,root);
    if (!direct) report_trace("outer",&remote,dest);
    puts("equal");
    release(root);
    if (!direct) release(dest);
    alarm(0);
}

/* A second host samples the same settled references while a remote viewer
 * drives the loop. Timestamps here start before the SSH "armed" reply.
 * They can establish order and gaps, but never end-to-end latency. */
static void watch_motion(Eye *root) {
    if (!nrefs) exit(12);
    Trace trace={0};
    alarm(52);
    raw_start(root->d);
    start(root);
    trace.current=trace.initial=identify(root->before);
    uint64_t origin=now_us(),next=origin;
    puts("armed");
    for (;;) {
        observe(root,&trace,origin);
        struct pollfd fd={.fd=0,.events=POLLIN};
        if (poll(&fd,1,0)>0) {
            if (getchar()!='.') exit(8);
            break;
        }
        uint64_t t=now_us();
        next+=STEP_US;
        if (next<=t) next=t+STEP_US;
        struct timespec ts={.tv_sec=next/1000000,.tv_nsec=(next%1000000)*1000};
        clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
    }
    raw_end(root->d,"received");
    report_trace("server",&trace,root);
    release(root);
    alarm(0);
}
