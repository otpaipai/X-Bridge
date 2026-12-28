/*
 * Experimental hook for one little-endian, unredirected 24/32 Xvfb screen.
 * The DIX thread is the only writer. No network, waits or remote state here.
 * See docs/protocol.md for the private, local slot ABI.
 */
#include <dix-config.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <signal.h>
#include <stdio.h>
#include <sys/socket.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include "windowstr.h"
#include "gcstruct.h"
#include "pixmapstr.h"
#include "damage.h"
#include "dix.h"
#include "dixstruct.h"
#include "globals.h"
#include <X11/Xproto.h>
#include "privates.h"
#include "randrstr.h"
#include "xb_abi_limits.h"
#include "xb_capture.h"

#define MAX_OBJECTS XB_MAX_CAPTURE_SURFACES
#define MAX_OPS XB_MAX_OPS
#define MAX_PIXELS XB_MAX_PIXELS
#define MAX_WORK (16U * MAX_PIXELS)
#define MAX_TREE_BYTES (192U * 1024U)
#define MAX_MASK_ROWS (16U * 1024U)
#define MAX_NODES 1024
#define MAX_LEARNS 128
#define RESOURCE_BUDGET XB_RESOURCE_BUDGET
#define RGB 0x00ffffffU
enum { XB_CREATE = 1, XB_DROP, XB_FILL, XB_COPY, XB_MOVE, XB_PATCH, XB_SAVE,
       XB_LOGIC, XB_LINE, XB_GLYPH };
enum { RESET = 1, OVERFLOW = 2, BUSY = 4, FORCED = 8, PIXELS = 16,
       UNPROVEN = 32 };
typedef struct {
    uint32_t kind, dst, dgen, src, sgen, x, y, w, h, sx, sy, value;
} Op;
typedef struct {
    uint32_t ready, losses, limit, control;
    uint32_t magic, flags, width, height, count, bytes, dirty, examined;
    uint32_t accepted, rejected, accepted_area, rejected_area;
    uint32_t reserved[16];
    Op entries[MAX_OPS];
    unsigned char pixels[];
} Slot;
_Static_assert(sizeof(Op) == 48 && sizeof(Slot) == 128 + MAX_OPS * 48, "slot ABI");

typedef struct {
    PixmapPtr pix;
    uint32_t id, gen;
    uint64_t last_visible;
    DamagePtr damage;
    /* The remote replica cannot be used as a source in this region. */
    RegionRec invalid;
} Object;

static Slot *slot;
static size_t slot_len;
static Object objects[MAX_OBJECTS];
static uint32_t generation = 1, flags, count, group, examined, accepted, rejected;
static uint32_t accepted_area, rejected_area, w, h, limit = MAX_OPS;
static size_t tracked_bytes;
static RegionRec dirty;
static Op ops[MAX_OPS];
static Bool publishing;
static int enabled = -1;
static int live_memfd = -1;
static int live_notify_fd = -1;
static CloseScreenProcPtr orig_close_screen;
/* Private control bit, never part of the publication flags. */
enum { ARM_WAKE = 64 };
static int live_wake = -1;
static Bool wake_armed;
static Bool split_copies;
static Bool root_only;
static Bool with_tree;
static Bool visible_pixmaps;
static Bool raster_ops;
static Bool with_masks;
static unsigned mask_rows, mask_count;
static uint32_t mask_data[MAX_MASK_ROWS];
static struct {
    Bool active, failed;
    unsigned ops, glyphs, rows;
} text_batch;
static Bool span_request;
static Bool filled_screen;
/* Local scratch for the generic fbSegment path, one clipped run per box. */
static struct {
    Bool active;
    unsigned edges, used;
    Op runs[1024];
} line_batch;
static DevPrivateKeyRec serial_key, ordinary_key;
static uint64_t visible_serial;
static uint32_t next_serial;
static unsigned screen_dpi_x, screen_dpi_y;
static CARD32 last_mm_w, last_mm_h;

/* Optional XBD1 diagnostics, local to the control socket's owner. All areas
 * count clipping at each operation, so two writes can cover one pixel twice.
 * No coordinates, drawable IDs or offscreen pixels leave this hook. */
enum Metric {
    FIRST_DAMAGE_US, PUBLISH_US, READBACK_END_US,
    COPY_CALLS, COPY_ROOT, COPY_PIXMAP, COPY_MOVE,
    USED, NO_SOURCE, BAD_GC, COLD, INVALIDATED, OUTSIDE_SOURCE,
    LEARN_QUEUED, CANCEL_ROOT, CANCEL_PIXMAP, LEARN_SAVED,
    DAMAGE_COPY, DAMAGE_PUT, DAMAGE_EXTENSION, DAMAGE_CLEAR, DAMAGE_DRAW,
    DAMAGE_TEXT, DAMAGE_WINDOW, DAMAGE_INTERNAL, DAMAGE_OTHER, DAMAGE_PIXMAP,
    FILL_ROOT, FILL_REJECTED, COMPOSITE_AUTO, MAX_DAMAGE_AREA, MAX_DAMAGE_OPCODE, MAX_DAMAGE_MINOR,
    METRICS
};
static uint64_t metrics[METRICS];
static Bool with_metrics;
static unsigned damage_opcode, damage_minor;

static uint64_t
now_us(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t))
        return 0;
    return (uint64_t)t.tv_sec * 1000000 + t.tv_nsec / 1000;
}

static inline unsigned
box_pixels(const BoxRec *b)
{
    return (unsigned)(b->x2 - b->x1) * (unsigned)(b->y2 - b->y1);
}

/* A pending equality between one area of a regular X11 pixmap and a visible
 * screen area. Nothing is read from the pixmap or sent until publication.
 * Either side changing cancels the equality, even on a partial overlap. */
typedef struct {
    Object *object;
    BoxRec from, to;
} Learn;
static Learn learns[MAX_LEARNS];
static unsigned nlearns;

static Bool
overlap(const BoxRec *a, const BoxRec *b)
{
    return a->x1 < b->x2 && a->x2 > b->x1 && a->y1 < b->y2 && a->y2 > b->y1;
}

static void
cancel_learns(Object *o, const BoxRec *box, RegionPtr region)
{
    for (unsigned i = 0; i < nlearns; ++i) {
        Learn *l = &learns[i];
        if (!l->object || (o != objects && o != l->object))
            continue;
        BoxPtr r = o == objects ? &l->to : &l->from;
        if ((!box && !region) || (box && overlap(box, r)) ||
            (region && RegionContainsRect(region, r) != rgnOUT)) {
            if (with_metrics)
                metrics[o == objects ? CANCEL_ROOT : CANCEL_PIXMAP] += box_pixels(r);
            l->object = NULL;
        }
    }
}

/* With XBG1, the planner owns the last anonymous handle and generation 2.
 * Reserve its full screen even when an individual tree is truncated. */
static inline unsigned
object_limit(void)
{
    return root_only ? 1 : MAX_OBJECTS - (with_tree ? 1 : 0);
}

static inline size_t
pixmap_budget(void)
{
    if (!with_tree)
        return RESOURCE_BUDGET;
    size_t reserve = (size_t)w * (size_t)h * 4U;
    return reserve >= RESOURCE_BUDGET ? 0 : RESOURCE_BUDGET - reserve;
}

/* One hint at most between armed publications, even if an operation
 * consumes the Damage region and makes it nonempty again. The ordinary
 * publication still owns all clipping, validation and recovery. */
static void
signal_change(void)
{
    if (wake_armed) {
        wake_armed = FALSE;
        ssize_t result;
        do {
            result = send(live_wake, "D", 1, MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (result < 0 && errno == EINTR);
        /* Saturation already means readable. A timer also polls for changes. */
    }
}

static void
root_nonempty(DamagePtr damage, RegionPtr region, void *context)
{
    (void)damage;
    (void)region;
    (void)context;
    if (with_metrics && !publishing) {
        /* Capture the origin of the transition to nonempty. Server work
         * may happen outside dispatch, before the next unrelated request
         * drains the accumulated Damage region. */
        ClientPtr client = GetCurrentClient();
        damage_opcode = client ? client->majorOp : 0;
        damage_minor = damage_opcode >= 128 ? client->minorOp : 0;
        if (!metrics[FIRST_DAMAGE_US])
            metrics[FIRST_DAMAGE_US] = now_us();
    }
    signal_change();
}

static void
force_reset(uint32_t cause)
{
    signal_change();
    flags |= RESET | cause;
}

static void
check_region(RegionPtr r)
{
    if (RegionBroken(r) || RegionNumRects(r) > MAX_OPS)
        force_reset(UNPROVEN);
}

static void
include(RegionPtr r, BoxPtr b)
{
    RegionRec rect;
    RegionInit(&rect, b, 1);
    RegionUnion(r, r, &rect);
    RegionUninit(&rect);
    check_region(r);
}

static Object *
lookup(DrawablePtr d)
{
    PixmapPtr p;
    if (!d || d->depth != 24 || d->bitsPerPixel != 32)
        return NULL;
    p = d->type == DRAWABLE_WINDOW ?
        d->pScreen->GetWindowPixmap((WindowPtr)d) : (PixmapPtr)d;
    if (p)
        for (unsigned i = 0; i < object_limit(); ++i)
            if (objects[i].pix == p)
                return &objects[i];
    return NULL;
}

static void
on_damage_destroy(DamagePtr dmg, void *closure)
{
    Object *o = closure;
    if (!o || o->damage != dmg)
        return;
    cancel_learns(o, NULL, NULL);
    if (o->id && o->pix)
        tracked_bytes -= (size_t)o->pix->drawable.width * o->pix->drawable.height * 4;
    RegionUninit(&o->invalid);
    *o = (Object){0};
}

static Bool
track(Object *o, PixmapPtr p, uint32_t id, uint32_t gen)
{
    BoxRec full = { 0, 0, p->drawable.width, p->drawable.height };
    Bool watch = o == objects && (live_wake >= 0 || with_metrics);
    DamagePtr dmg = DamageCreate(watch ? root_nonempty : NULL, on_damage_destroy,
                                 watch ? DamageReportNonEmpty : DamageReportNone, FALSE,
                                 p->drawable.pScreen, o);
    if (!dmg)
        return FALSE;
    DamageRegister(&p->drawable, dmg);
    *o = (Object){ .pix = p, .id = id, .gen = gen, .damage = dmg };
    RegionInit(&o->invalid, &full, 1);
    return TRUE;
}

static void
forget(Object *o)
{
    if (o->pix) {
        DamagePtr dmg = o->damage;
        cancel_learns(o, NULL, NULL);
        if (o->id)
            tracked_bytes -= (size_t)o->pix->drawable.width * o->pix->drawable.height * 4;
        RegionUninit(&o->invalid);
        *o = (Object){0};
        if (dmg)
            DamageDestroy(dmg);
    }
}

static Op *
record(uint32_t kind, Object *dst, const BoxRec *b)
{
    if (dst == objects)
        signal_change();
    if (count >= limit) {
        force_reset(OVERFLOW);
        return NULL;
    }
    Op *op = &ops[count++];
    *op = (Op){ .kind = kind, .dst = dst->id, .dgen = dst->gen };
    if (b) {
        op->x = b->x1;
        op->y = b->y1;
        op->w = b->x2 - b->x1;
        op->h = b->y2 - b->y1;
    }
    return op;
}

void
xb_create(PixmapPtr p)
{
    /* Only DIX CreatePixmap allocations have this tag. A SHM pixmap can
     * change with no X request. Even a complete previous view is unsafe. */
    if (visible_pixmaps) {
        if (p->drawable.depth == 24 && p->drawable.bitsPerPixel == 32)
            dixSetPrivate(&p->devPrivates, &ordinary_key, p);
        return;
    }
    if (object_limit() == 1 || !slot || flags || publishing || p->drawable.depth != 24 ||
        p->drawable.bitsPerPixel != 32 || !p->drawable.id)
        return;
    unsigned width = p->drawable.width, height = p->drawable.height;
    if (width > XB_MAX_SIDE || height > XB_MAX_SIDE || generation == UINT32_MAX)
        return;
    size_t size = (size_t)width * (size_t)height * 4U;
    if (size > RESOURCE_BUDGET || tracked_bytes > RESOURCE_BUDGET - size)
        return;
    for (unsigned i = 1; i < MAX_OBJECTS; ++i) {
        Object *o = &objects[i];
        if (!o->pix) {
            if (track(o, p, p->drawable.id, ++generation)) {
                BoxRec full = { 0, 0, width, height };
                tracked_bytes += size;
                record(XB_CREATE, o, &full);
            }
            return;
        }
    }
}

void
xb_free(PixmapPtr p, XID id)
{
    if (visible_pixmaps && p->drawable.id == id)
        dixSetPrivate(&p->devPrivates, &ordinary_key, NULL);
    if (!slot)
        return;
    Object *o = lookup(&p->drawable);
    if (o && o->id && (visible_pixmaps ? p->drawable.id : o->id) == id) {
        if (!flags && o->gen)
            record(XB_DROP, o, NULL);
        forget(o);
    }
}

/* Enroll only when a real, clipped CopyArea reached the screen. Evict
 * before reusing a slot. An operation earlier in this frame may still read
 * the old generation and must be emitted before its drop. */
static Object *
visible_source(PixmapPtr p)
{
    unsigned width = p->drawable.width, height = p->drawable.height;
    if (width > XB_MAX_SIDE || height > XB_MAX_SIDE || generation == UINT32_MAX ||
        !p->devPrivates || dixGetPrivate(&p->devPrivates, &ordinary_key) != p)
        return NULL;
    size_t size = (size_t)width * (size_t)height * 4U;
    size_t budget = pixmap_budget();
    if (size < 4096U * 4U || size > budget)
        return NULL;
    for (;;) {
        Object *victim = NULL, *empty = NULL;
        for (unsigned i = 1; i < object_limit(); ++i) {
            Object *o = &objects[i];
            if (!o->pix) {
                if (!empty)
                    empty = o;
            } else if (!victim || o->last_visible < victim->last_visible) {
                victim = o;
            }
        }
        if (empty && tracked_bytes <= budget && budget - tracked_bytes >= size) {
            if (!track(empty, p, empty - objects, 0))
                return NULL;
            tracked_bytes += size;
            return empty;
        }
        if (!victim || count >= limit)
            return NULL;
        if (victim->gen)
            record(XB_DROP, victim, NULL);
        forget(victim);
    }
}

static Bool
inside(Object *o, int x, int y, int width, int height)
{
    return x >= 0 && y >= 0 && width > 0 && height > 0 &&
        (o != objects || (x + width <= (int)w && y + height <= (int)h)) &&
        x + width <= o->pix->drawable.width && y + height <= o->pix->drawable.height;
}

static Bool
plain(GCPtr gc)
{
    return gc && gc->alu == GXcopy && (gc->planemask & RGB) == RGB;
}

static void
written(Object *dst, BoxPtr b, Bool known)
{
    if (nlearns)
        cancel_learns(dst, b, NULL);
    unsigned area = (b->x2 - b->x1) * (b->y2 - b->y1);
    ++examined;
    if (dst == objects)
        include(&dirty, b);
    if (!known) {
        ++rejected;
        rejected_area += min(area, UINT32_MAX - rejected_area);
        include(&dst->invalid, b);
        return;
    }
    ++accepted;
    accepted_area += min(area, UINT32_MAX - accepted_area);
    RegionRec r;
    RegionInit(&r, b, 1);
    RegionSubtract(&dst->invalid, &dst->invalid, &r);
    RegionPtr pending = DamageRegion(dst->damage);
    RegionSubtract(pending, pending, &r);
    RegionUninit(&r);
    check_region(&dst->invalid);
    check_region(pending);
}

static Bool
solid_request(void)
{
    ClientPtr client = GetCurrentClient();
    if (!client)
        return FALSE;
    switch (client->majorOp) {
    case X_PolyPoint:
    case X_PolyFillRectangle:
    case X_PolyRectangle:
    case X_FillPoly:
    case X_PolyFillArc:
    case X_PolyArc:
    case X_PolySegment:
    case X_PolyLine:
        return TRUE;
    default:
        return FALSE;
    }
}

/* A core text request can contain many runs and multiple fonts. Do not
 * commit a prefix when any glyph is clipped, too large, or not captured. */
void
xb_text_abort(void)
{
    if (text_batch.active)
        text_batch.failed = TRUE;
}

static Op *
text_op(DrawablePtr d, GCPtr gc, int x, int y, int width, int height,
        uint32_t color, unsigned kind)
{
    if (!text_batch.active || text_batch.failed)
        return NULL;
    ClientPtr client = GetCurrentClient();
    if (!slot || flags || publishing || !client || d->type != DRAWABLE_WINDOW ||
        ((xPolyTextReq *)client->requestBuffer)->drawable != d->id ||
        lookup(d) != objects || !plain(gc) || gc->fillStyle != FillSolid ||
        !inside(objects, x, y, width, height) ||
        count + text_batch.ops + 1 + mask_count + text_batch.glyphs +
            (kind == XB_GLYPH) > limit) {
        xb_text_abort();
        return NULL;
    }
    Op *op = &ops[count + text_batch.ops++];
    *op = (Op){kind, 0, 1, 0, 0, x, y, width, height, 0, 0, color & RGB};
    return op;
}

void
xb_text_background(DrawablePtr d, GCPtr gc, RegionPtr clip, int x, int y,
                   int width, int height, uint32_t color)
{
    if (!text_batch.active || !width || !height)
        return;
    if (text_op(d, gc, x, y, width, height, color, XB_FILL)) {
        BoxRec b = {x, y, x+width, y+height};
        if (RegionContainsRect(clip, &b) != rgnIN)
            xb_text_abort();
    }
}

void
xb_glyph(DrawablePtr d, GCPtr gc, int x, int y, int width, int height,
         const unsigned char *bits, int stride, uint32_t color)
{
    if (!text_batch.active)
        return;
    if (!bits || stride != 4 || width < 1 || width > 32 || height < 1 || height > 64 ||
        mask_count + text_batch.glyphs >= 1024 ||
        mask_rows + text_batch.rows + height > MAX_MASK_ROWS) {
        xb_text_abort();
        return;
    }
    if (!text_op(d,gc,x,y,width,height,color,XB_GLYPH))
        return;
    /* This hook is called only after the fast path's fbGlyphIn() proof.
     * Never expose storage padding or bits outside the actual glyph. */
    uint32_t valid = UINT32_MAX >> (32-width);
    for (int i=0; i<height; ++i) {
        uint32_t row;
        memcpy(&row, bits + i*stride, sizeof(row));
        if (row & ~valid) {
            xb_text_abort();
            return;
        }
        mask_data[mask_rows + text_batch.rows++] = row;
    }
    ++text_batch.glyphs;
}

static void
finish_text(void)
{
    if (!text_batch.active)
        return;
    text_batch.active = FALSE;
    if (text_batch.failed || !text_batch.ops || !slot || flags || publishing)
        return;
    RegionPtr damage = DamageRegion(objects->damage);
    if (!RegionNotEmpty(damage) || RegionBroken(damage))
        return;
    if (nlearns)
        cancel_learns(objects,NULL,damage);
    RegionUnion(&dirty,&dirty,damage);
    check_region(&dirty);
    /* No newly valid rectangular claim. Transparent glyphs leave holes. */
    DamageEmpty(objects->damage);
    count += text_batch.ops;
    mask_count += text_batch.glyphs;
    mask_rows += text_batch.rows;
}

void
xb_fill(DrawablePtr d, GCPtr gc, int x, int y, int width, int height,
        uint32_t and_bits, uint32_t xor_bits)
{
    if (!slot || flags || publishing)
        return;
    Object *dst = lookup(d);
    if (!dst || (visible_pixmaps && dst != objects))
        return;
    if (text_batch.active) {
        xb_text_abort();
        return;
    }
    if (!inside(dst, x, y, width, height)) {
        force_reset(UNPROVEN);
        return;
    }
    BoxRec box = { x, y, x + width, y + height };
    if (span_request && dst == objects && d->type == DRAWABLE_WINDOW) {
        ClientPtr client = GetCurrentClient();
        if (client && ((xPolyFillRectangleReq *)client->requestBuffer)->drawable == d->id)
            filled_screen = TRUE;
    }
    Bool known = plain(gc) && gc->fillStyle == FillSolid;
    Bool logic = !known && raster_ops && dst == objects && gc &&
        gc->fillStyle == FillSolid && solid_request() &&
        (!(and_bits & RGB) || RegionContainsRect(&dst->invalid, &box) == rgnOUT);
    if (with_metrics && dst == objects) {
        metrics[FILL_ROOT] += box_pixels(&box);
        if (!known && !logic)
            metrics[FILL_REJECTED] += box_pixels(&box);
    }
    written(dst, &box, known || logic);
    if (known) {
        Op *op = record(XB_FILL, dst, &box);
        if (op)
            op->value = gc->fgPixel & RGB;
    } else if (logic) {
        Op *op = record(XB_LOGIC, dst, &box);
        if (op) {
            op->src = and_bits & RGB;
            op->sgen = xor_bits & RGB;
        }
    }
}

/* fbPolyPoint has normalized CoordModePrevious at this point. Only
 * replace a bounded request wholly within a single clip rectangle. Leave
 * the ordinary Damage fallback intact for any partially clipped request.
 * Preserve request order, including repeated points with XOR or a mask. */
void
xb_points(DrawablePtr d, GCPtr gc, int n, xPoint *points, RegionPtr clip,
          uint32_t and_bits, uint32_t xor_bits)
{
    if (!slot || flags || publishing || !raster_ops || !span_request ||
        n <= 0 || n > 256 || n > limit - count || d->type != DRAWABLE_WINDOW ||
        lookup(d) != objects || !gc || gc->fillStyle != FillSolid ||
        RegionNumRects(clip) != 1)
        return;
    ClientPtr client = GetCurrentClient();
    if (!client || client->majorOp != X_PolyPoint ||
        client->req_len != sizeof(xPolyPointReq) / 4 + n ||
        ((xPolyPointReq *)client->requestBuffer)->drawable != d->id)
        return;
    BoxPtr box = RegionExtents(clip);
    for (int i = 0; i < n; ++i) {
        int x = d->x + points[i].x, y = d->y + points[i].y;
        if (x < box->x1 || x >= box->x2 || y < box->y1 || y >= box->y2)
            return;
    }
    for (int i = 0; i < n; ++i)
        xb_fill(d, gc, d->x + points[i].x, d->y + points[i].y, 1, 1,
                and_bits, xor_bits);
}

void
xb_request_begin(unsigned opcode)
{
    if (!raster_ops && !with_masks)
        return;
    if (with_masks && (opcode == X_PolyText8 || opcode == X_PolyText16 ||
                       opcode == X_ImageText8 || opcode == X_ImageText16)) {
        xb_request_done();
        memset(&text_batch, 0, sizeof(text_batch));
        text_batch.active = TRUE;
        return;
    }
    if (!raster_ops)
        return;
    /* The pinned fb backend uses fbFill/fbFillSpans, or fbPolyPoint
     * with all points checked together. Preserve unrelated pending damage
     * before a candidate can consume its own aggregate damage. */
    Bool spans = opcode == X_PolyPoint || opcode == X_PolyFillRectangle || opcode == X_FillPoly ||
        opcode == X_PolyFillArc;
    if (spans || opcode == X_PolyLine || opcode == X_PolySegment || opcode == X_PolyRectangle)
        xb_request_done();
    span_request = spans;
    filled_screen = FALSE;
    line_batch.active = opcode == X_PolyLine || opcode == X_PolySegment ||
        opcode == X_PolyRectangle;
    line_batch.edges = line_batch.used = 0;
}

Bool
xb_segment_start(DrawablePtr d, GCPtr gc)
{
    if (!line_batch.active || !slot || flags || publishing || gc->lineWidth ||
        gc->lineStyle != LineSolid || gc->fillStyle != FillSolid ||
        d->type != DRAWABLE_WINDOW || lookup(d) != objects)
        return FALSE;
    ++line_batch.edges;
    return TRUE;
}

void
xb_segment_run(int x, int y, int dx, int dy, int error, int len)
{
    if (!len || !line_batch.active)
        return;
    int major = max(abs(dx), abs(dy));
    if (line_batch.used == 1024 || !inside(objects, x, y, 1, 1) ||
        dx < -65535 || dx > 65535 || dy < -65535 || dy > 65535 ||
        len < 0 || len > (int)XB_MAX_SIDE || len > major + 1 ||
        (major ? (error >= 0 || error < -2*major) : (error > 0 || error < -1))) {
        line_batch.active = FALSE;
        return;
    }
    line_batch.runs[line_batch.used++] = (Op) {
        XB_LINE, 0, 1, 0, 0, x, y, len, 1, dx, dy, error
    };
}

/* Keep the native Xorg drawing path intact. A request fully processed by
 * fbSegment has the exact clipped starts and error terms. For the optimized
 * 32-bit route, relative points are now absolute; require all endpoints in
 * one clip. Never concatenate parts of a mixed request out of order. */
void
xb_lines(DrawablePtr d, GCPtr gc, int n, xPoint *points, xSegment *segments,
         RegionPtr clip, uint32_t and_bits, uint32_t xor_bits, unsigned bias)
{
    if (!line_batch.active || !slot || flags || publishing || n < 1 || n > 1024 ||
        d->type != DRAWABLE_WINDOW || lookup(d) != objects || RegionNumRects(clip) < 1 ||
        gc->lineWidth || gc->lineStyle != LineSolid || gc->fillStyle != FillSolid)
        return;
    ClientPtr client = GetCurrentClient();
    int edges = points ? n - 1 : n;
    if (!client)
        return;
    Bool single_rect = points && n == 5 && client->majorOp == X_PolyRectangle &&
        client->req_len == 5;
    if ((!single_rect && (client->majorOp != (points ? X_PolyLine : X_PolySegment) ||
        client->req_len != 3 + (points ? n : 2 * n))) ||
        ((xPolyLineReq *)client->requestBuffer)->drawable != d->id ||
        edges <= 0 || edges > limit - count)
        return;
    BoxPtr clip_box = RegionExtents(clip);
    Bool draw_last = gc->capStyle != CapNotLast;
    Bool closed = points && points[n-1].x == points[0].x && points[n-1].y == points[0].y;
    unsigned run = 0, pixels = 0;
    if (line_batch.edges) {
        if (line_batch.edges != edges || line_batch.used > limit-count)
            return;
        for (unsigned i = 0; i < line_batch.used; ++i) {
            Op op = line_batch.runs[i];
            op.src = and_bits & RGB;
            op.sgen = xor_bits & RGB;
            pixels += op.w;
            ops[count + run++] = op;
        }
    } else if (RegionNumRects(clip) != 1) {
        return;
    }
    for (int i = 0; !line_batch.edges && i < edges; ++i) {
        int x = d->x + (points ? points[i].x : segments[i].x1);
        int y = d->y + (points ? points[i].y : segments[i].y1);
        int x2 = d->x + (points ? points[i+1].x : segments[i].x2);
        int y2 = d->y + (points ? points[i+1].y : segments[i].y2);
        if (!inside(objects, x, y, 1, 1) || !inside(objects, x2, y2, 1, 1) ||
            x < clip_box->x1 || x2 < clip_box->x1 || x >= clip_box->x2 || x2 >= clip_box->x2 ||
            y < clip_box->y1 || y2 < clip_box->y1 || y >= clip_box->y2 || y2 >= clip_box->y2)
            return;
        int ax = abs(x2-x), ay = abs(y2-y);
        unsigned octant = ((x2 < x) << 2) | ((y2 < y) << 1) | (ay > ax);
        Bool last = draw_last && (!points || (i == edges-1 && !closed));
        int major = max(ax,ay);
        unsigned len = major + last;
        if (!len)
            continue;
        /* Unpublished until all edges pass. Overlap and XOR order matter. */
        ops[count + run++] = (Op){
            XB_LINE, 0, 1, and_bits & RGB, xor_bits & RGB, x, y, len, 1, x2-x, y2-y,
            -major - (int)((bias >> octant) & 1)
        };
        pixels += len;
    }
    RegionPtr damage = DamageRegion(objects->damage);
    if (!RegionNotEmpty(damage) || RegionBroken(damage))
        return;
    if (nlearns)
        cancel_learns(objects, NULL, damage);
    RegionUnion(&dirty, &dirty, damage);
    check_region(&dirty);
    /* Leave any previous invalid area invalid. The final patch after all
     * operations repairs such pixels, even for XOR against an unknown value. */
    DamageEmpty(objects->damage);
    count += run;
    accepted += run;
    examined += run;
    accepted_area += min(pixels, UINT32_MAX - accepted_area);
}

static void
copy_boxes(Object *src, Object *dst, BoxPtr boxes, int n, int dx, int dy,
           int move, enum Metric outcome, Bool learn)
{
    Bool known = outcome == USED;
    for (int i = 0; i < n && !flags; ++i) {
        BoxPtr b = boxes + i;
        if (with_metrics && dst == objects) {
            unsigned pixels = box_pixels(b);
            metrics[move ? COPY_MOVE : src == objects ? COPY_ROOT : COPY_PIXMAP] += pixels;
            metrics[outcome] += pixels;
        }
        written(dst, b, known);
        if (known) {
            Op *op = record(move ? XB_MOVE : XB_COPY, dst, b);
            if (op) {
                op->src = src->id;
                op->sgen = src->gen;
                op->sx = b->x1 + dx;
                op->sy = b->y1 + dy;
                op->value = group;
            }
        } else if (learn && nlearns < MAX_LEARNS) {
            /* DamageCopyArea marked this exact write before entering fb.
             * Keep dst invalid for the final root patch. Exclude only this
             * known write from the check for LATER conflicting Damage. */
            RegionRec r;
            RegionPtr damage = DamageRegion(dst->damage);
            RegionInit(&r, b, 1);
            RegionSubtract(damage, damage, &r);
            RegionUninit(&r);
            check_region(damage);
            if (with_metrics)
                metrics[LEARN_QUEUED] += box_pixels(b);
            learns[nlearns++] = (Learn) {
                src, {b->x1 + dx, b->y1 + dy, b->x2 + dx, b->y2 + dy}, *b
            };
        }
    }
}

/* Partition the entire group in source coordinates before modifying dst.
 * This is essential for an overlapping copy on the root. A highly fragmented
 * partition is cheaper and safer to leave to the normal lossless path. */
static Bool
partition_copy(Object *src, Object *dst, BoxPtr boxes, int n, int dx, int dy, int move,
               Bool learn)
{
    RegionRec requested, valid, missing;
    Bool used = FALSE;
    RegionNull(&valid);
    RegionNull(&missing);
    if (RegionInitBoxes(&requested, boxes, n)) {
        RegionTranslate(&requested, dx, dy);
        if (RegionSubtract(&valid, &requested, &src->invalid) &&
            RegionIntersect(&missing, &requested, &src->invalid) &&
            RegionNotEmpty(&valid) && RegionNumRects(&valid) <= limit - count &&
            RegionNumRects(&valid) + RegionNumRects(&missing) <= n + 256) {
            RegionTranslate(&valid, -dx, -dy);
            RegionTranslate(&missing, -dx, -dy);
            copy_boxes(src, dst, RegionRects(&missing), RegionNumRects(&missing),
                       dx, dy, move, INVALIDATED, learn);
            copy_boxes(src, dst, RegionRects(&valid), RegionNumRects(&valid),
                       dx, dy, move, USED, FALSE);
            used = TRUE;
        }
    }
    RegionUninit(&requested);
    RegionUninit(&valid);
    RegionUninit(&missing);
    return used;
}

void
xb_copy(DrawablePtr s, DrawablePtr d, GCPtr gc, BoxPtr boxes, int n,
        int dx, int dy, int move)
{
    if (!slot || flags || publishing || n <= 0)
        return;
    Object *dst = lookup(d), *src = lookup(s);
    if (!dst || (visible_pixmaps && !dst->gen))
        return;
    if (text_batch.active) {
        xb_text_abort();
        return;
    }
    if (n > MAX_OPS) {
        force_reset(OVERFLOW);
        return;
    }
    Bool can_learn = FALSE;
    if (visible_pixmaps && dst == objects && !move && plain(gc) &&
        s->type == DRAWABLE_PIXMAP && d->type == DRAWABLE_WINDOW) {
        ClientPtr client = GetCurrentClient();
        can_learn = client && client->majorOp == X_CopyArea;
        if (can_learn) {
            if (!src)
                src = visible_source((PixmapPtr)s);
            if (src && src != objects)
                src->last_visible = ++visible_serial;
        }
    }
    Bool known = src && (move || plain(gc));
    Bool missing = FALSE;
    /* Test ALL sources against one pre-copy state, before any destination
       can make an overlapping source look valid. */
    for (int i = 0; i < n; ++i) {
        BoxPtr b = boxes + i;
        int width = b->x2 - b->x1, height = b->y2 - b->y1;
        if (!inside(dst, b->x1, b->y1, width, height)) {
            force_reset(UNPROVEN);
            return;
        }
        if (known) {
            BoxRec from = { b->x1 + dx, b->y1 + dy, b->x2 + dx, b->y2 + dy };
            if (!inside(src, b->x1 + dx, b->y1 + dy, width, height))
                known = FALSE;
            else if (!missing && RegionContainsRect(&src->invalid, &from) != rgnOUT)
                missing = TRUE;
        }
    }
    Bool learn = can_learn && known && missing && src != objects;
    if (with_metrics && dst == objects)
        ++metrics[COPY_CALLS];
    ++group;
    if (known && src->gen && missing && split_copies &&
        partition_copy(src, dst, boxes, n, dx, dy, move, learn))
        return;
    enum Metric outcome = !move && !plain(gc) ? BAD_GC :
        !src ? NO_SOURCE : !known ? OUTSIDE_SOURCE :
        !src->gen ? COLD : missing ? INVALIDATED : USED;
    copy_boxes(src, dst, boxes, n, dx, dy, move, outcome, learn);
}

static uint32_t area(RegionPtr);

/* Automatic Composite redirection is asynchronous. Count only the
 * clipped area offered to the final screen pixmap. Never use that area
 * to claim that a copy is possible or to access a redirected pixmap. */
void
xb_composite_auto(WindowPtr parent, RegionPtr region)
{
    if (with_metrics && slot && !publishing && !RegionBroken(region) &&
        lookup(&parent->drawable) == objects)
        metrics[COMPOSITE_AUTO] += area(region);
}

/* Residual Damage can overlap hook coverage and other requests. Only the
 * final, canonical region at publish time is a measure of bytes read. */
static void
count_damage(unsigned object, RegionPtr region)
{
    unsigned op = damage_opcode;
    enum Metric metric = object ? DAMAGE_PIXMAP :
        op == X_CopyArea || op == X_CopyPlane ? DAMAGE_COPY :
        op == X_PutImage ? DAMAGE_PUT :
        op >= 128 ? DAMAGE_EXTENSION :
        op == X_ClearArea ? DAMAGE_CLEAR :
        op >= X_PolyPoint && op <= X_PolyFillArc ? DAMAGE_DRAW :
        op >= X_PolyText8 && op <= X_ImageText16 ? DAMAGE_TEXT :
        op >= X_CreateWindow && op <= X_CirculateWindow ? DAMAGE_WINDOW :
        !op ? DAMAGE_INTERNAL : DAMAGE_OTHER;
    unsigned pixels = area(region);
    metrics[metric] += pixels;
    if (!object && pixels > metrics[MAX_DAMAGE_AREA]) {
        metrics[MAX_DAMAGE_AREA] = pixels;
        metrics[MAX_DAMAGE_OPCODE] = op;
        metrics[MAX_DAMAGE_MINOR] = damage_minor;
    }
}

void
xb_request_done(void)
{
    finish_text();
    Bool complete = span_request && filled_screen;
    span_request = filled_screen = FALSE;
    line_batch.active = FALSE;
    if (!slot || publishing)
        return;
    for (unsigned i = 0; i < object_limit(); ++i) {
        Object *o = &objects[i];
        if (!o->pix)
            continue;
        RegionPtr r = DamageRegion(o->damage);
        check_region(r);
        /* Every actual, already-clipped span, including unsupported ones,
         * went through written(). The coarse boxes left in Damage between
         * spans are not writes. Never clear pre-existing invalid content. */
        if (!i && complete && !flags) {
            DamageEmpty(o->damage);
            continue;
        }
        if (RegionNotEmpty(r)) {
            BoxRec bounds = {
                0, 0,
                i ? (int)o->pix->drawable.width : (int)w,
                i ? (int)o->pix->drawable.height : (int)h,
            };
            RegionRec clipped;
            RegionInit(&clipped, &bounds, 1);
            RegionIntersect(&clipped, &clipped, r);
            check_region(&clipped);
            if (RegionNotEmpty(&clipped)) {
                if (with_metrics && !RegionBroken(&clipped))
                    count_damage(i, &clipped);
                if (nlearns)
                    cancel_learns(o, NULL, &clipped);
                RegionUnion(&o->invalid, &o->invalid, &clipped);
                check_region(&o->invalid);
                if (!i) {
                    RegionUnion(&dirty, &dirty, &clipped);
                    check_region(&dirty);
                }
            }
            RegionUninit(&clipped);
            DamageEmpty(o->damage);
        }
    }
}

static void xb_reset_state(void);

static Bool
xb_close_screen(ScreenPtr screen)
{
    CloseScreenProcPtr close_fn = orig_close_screen;
    orig_close_screen = NULL;
    if (live_notify_fd >= 0)
        RemoveNotifyFd(live_notify_fd);
    xb_reset_state();
    if (close_fn) {
        screen->CloseScreen = close_fn;
        return (*close_fn)(screen);
    }
    return TRUE;
}

static Bool
open_slot(WindowPtr root)
{
    const char *env = getenv("XB_CAPTURE_FD");
    struct stat st;
    char *end;
    if ((!env && live_memfd < 0) || root->drawable.pScreen->myNum || root->drawable.depth != 24 ||
        root->drawable.bitsPerPixel != 32)
        return FALSE;
    long fd = live_memfd >= 0 ? live_memfd : strtol(env, &end, 10);
    w = root->drawable.width;
    h = root->drawable.height;
    if (fd < 3 || fd > INT32_MAX || (live_memfd < 0 && *end) || !w || !h ||
        w > XB_MAX_SIDE || h > XB_MAX_SIDE ||
        (uint64_t)w * (uint64_t)h > MAX_PIXELS)
        return FALSE;
    size_t len = sizeof(Slot) + (size_t)w * (size_t)h * 4U;
    if (with_tree)
        len += MAX_TREE_BYTES;
    if (with_masks)
        len += sizeof(mask_data);
    if (with_metrics)
        len += sizeof(metrics);
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size != (off_t)len)
        return FALSE;
    int seals = fcntl(fd, F_GET_SEALS);
    if (seals < 0 || !(seals & F_SEAL_SHRINK) || !(seals & F_SEAL_GROW))
        return FALSE;
    Slot *ptr = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (ptr == MAP_FAILED)
        return FALSE;
    ScreenPtr screen = root->drawable.pScreen;
    if (!track(objects, screen->GetScreenPixmap(screen), 0, 1)) {
        munmap(ptr, len);
        return FALSE;
    }
    RegionNull(&dirty);
    screen_dpi_x = screen_dpi_y = 0;
    last_mm_w = last_mm_h = 0;
    split_copies = with_tree || raster_ops || visible_pixmaps || with_masks ||
        getenv("XB_SPLIT_COPIES") != NULL;
    slot = ptr;
    slot_len = len;
    if (!orig_close_screen) {
        orig_close_screen = screen->CloseScreen;
        screen->CloseScreen = xb_close_screen;
    }
    force_reset(0);
    return TRUE;
}

static uint32_t
area(RegionPtr region)
{
    uint32_t sum = 0;
    BoxPtr b = RegionRects(region);
    for (int i = RegionNumRects(region); i > 0; --i, ++b)
        sum += (b->x2 - b->x1) * (b->y2 - b->y1);
    return sum;
}

/* Optional local metadata, taken at the same boundary as the patch pixels.
 * Never read an obscured window's backing image, properties or title.
 * A private generation survives restacking and changes on XID reuse. */
typedef struct { uint32_t serial, index; } WindowIdentity;
typedef struct { uint32_t *data, words, nodes, visits; } Tree;

static int
visit_window(WindowPtr win, void *arg)
{
    Tree *tree = arg;
    if (++tree->visits > 4 * MAX_NODES)
        return WT_STOPWALKING;
    if (!win->viewable)
        return WT_DONTWALKCHILDREN;
    /* A redirected top-level frame still has screen-space geometry. Record
     * only its identity and geometry, never its pixmap-local clips or children.
     * A zero clip count cannot authorize an underlay restoration. */
    if (win->redirectDraw) {
        ++slot->reserved[3];
        if (!win->parent || win->parent->parent)
            return WT_DONTWALKCHILDREN;
    }
    if (tree->nodes >= MAX_NODES)
        return WT_STOPWALKING;
    RegionPtr region = win->parent ? &win->borderClip : &win->clipList;
    int n = win->redirectDraw ? 0 : RegionNumRects(region);
    if ((!win->redirectDraw && RegionBroken(region)) || n < 0 || n > MAX_OPS ||
        tree->words + 10 + 4 * n > MAX_TREE_BYTES / sizeof(uint32_t))
        return WT_STOPWALKING;
    WindowIdentity *key = dixLookupPrivate(&win->devPrivates, &serial_key);
    if (!key->serial) {
        if (next_serial == UINT32_MAX)
            return WT_STOPWALKING;
        key->serial = ++next_serial;
    }
    key->index = ++tree->nodes;
    WindowIdentity *parent = win->parent ?
        dixLookupPrivate(&win->parent->devPrivates, &serial_key) : NULL;
    uint32_t *out = tree->data + tree->words;
    *out++ = win->drawable.id;
    *out++ = key->serial;
    *out++ = parent ? parent->index : 0;
    *out++ = (win->overrideRedirect ? 1U : 0U) | (wBoundingShape(win) ? 2U : 0U);
    *out++ = win->drawable.x;
    *out++ = win->drawable.y;
    *out++ = win->drawable.width;
    *out++ = win->drawable.height;
    *out++ = win->borderWidth;
    *out++ = n;
    BoxPtr b = n ? RegionRects(region) : NULL;
    for (int i = 0; i < n; ++i, ++b) {
        *out++ = b->x1;
        *out++ = b->y1;
        *out++ = b->x2 - b->x1;
        *out++ = b->y2 - b->y1;
    }
    tree->words = out - tree->data;
    return win->redirectDraw ? WT_DONTWALKCHILDREN : WT_WALKCHILDREN;
}

static void
snapshot_tree(WindowPtr root, size_t bytes)
{
    memset(slot->reserved, 0, sizeof(slot->reserved));
    if (!with_tree || !count)
        return;
    Tree tree = { .data = (uint32_t *)(slot->pixels + bytes) };
    if (TraverseTree(root, visit_window, &tree) == WT_STOPWALKING || !tree.nodes) {
        slot->reserved[4] = tree.visits;
        return;  /* keep the whole raster frame, omit incomplete metadata */
    }
    slot->reserved[0] = 0x31474258;  /* XBG1 */
    slot->reserved[1] = tree.words * sizeof(uint32_t);
    slot->reserved[2] = tree.nodes;
}

static void
invalidate_pixmap(Object *o)
{
    BoxRec full = { 0, 0, o->pix->drawable.width, o->pix->drawable.height };
    RegionReset(&o->invalid, &full);
}

/* Match the client's per-transaction work, temporary copy and allocation
 * limits before publishing. Count dropped allocations too. The client
 * reserves them all before it can safely modify any committed pixels. */
static Bool
within_budget(RegionPtr residual)
{
    uint64_t work = area(residual), allocated = 0, scratch = 0;
    uint32_t last_group = 0;
    for (unsigned i = 0; i < count; ++i) {
        const Op *op = &ops[i];
        uint64_t n = (uint64_t)op->w * op->h;
        if (op->kind == XB_CREATE) {
            allocated += n * 4;
            if (allocated > pixmap_budget())
                return FALSE;
            continue;
        }
        if ((op->kind == XB_COPY || op->kind == XB_MOVE) && op->src == op->dst) {
            if (op->value == last_group) {
                scratch += n;
                if (scratch > MAX_PIXELS)
                    return FALSE;
            } else {
                last_group = op->value;
                scratch = n;
            }
        }
        work += n;
    }
    for (unsigned i = 0; i < nlearns; ++i) {
        if (learns[i].object) {
            const BoxRec *b = &learns[i].from;
            work += (b->x2 - b->x1) * (b->y2 - b->y1);
        }
    }
    return work <= MAX_WORK;
}

/* Reserve enough room for every mandatory patch first. Resource exhaustion
 * can only disable optional learning. Allocate anonymous handles lazily. */
static void
prepare_learns(unsigned patches)
{
    unsigned saves = 0;
    for (unsigned i = 0; i < nlearns; ++i) {
        Learn *l = &learns[i];
        Object *o = l->object;
        if (!o)
            continue;
        if (count + patches + saves + 1 + !o->gen > limit ||
            (!o->gen && generation == UINT32_MAX) ||
            RegionContainsRect(&objects->invalid, &l->to) != rgnIN) {
            l->object = NULL;
            continue;
        }
        if (!o->gen) {
            o->gen = ++generation;
            BoxRec full = { 0, 0, o->pix->drawable.width, o->pix->drawable.height };
            record(XB_CREATE, o, &full);
        }
        ++saves;
    }
}

/* These copies run AFTER the complete root image has been reconstructed.
 * A save is a client-side copy, never an upload of offscreen pixels. */
static void
commit_learns(void)
{
    for (unsigned i = 0; i < nlearns; ++i) {
        Learn *l = &learns[i];
        Object *o = l->object;
        if (!o)
            continue;
        Op *op = record(XB_SAVE, o, &l->from);
        if (with_metrics)
            metrics[LEARN_SAVED] += box_pixels(&l->from);
        op->src = objects->id;
        op->sgen = objects->gen;
        op->sx = l->to.x1;
        op->sy = l->to.y1;
        op->value = ++group;
        RegionRec r;
        RegionInit(&r, &l->from, 1);
        if (!RegionSubtract(&o->invalid, &o->invalid, &r) ||
            RegionNumRects(&o->invalid) > MAX_OPS)
            invalidate_pixmap(o);
        RegionUninit(&r);
    }
    nlearns = 0;
}

static void
publish(WindowPtr root, CARD32 frame)
{
    if (__atomic_load_n(&slot->ready, __ATOMIC_ACQUIRE)) {
        __atomic_add_fetch(&slot->losses, 1, __ATOMIC_RELAXED);
        force_reset(BUSY);
        return;
    }
    ScreenPtr screen = root->drawable.pScreen;
    if (w != root->drawable.width || h != root->drawable.height ||
        objects->pix != screen->GetScreenPixmap(screen)) {
        __atomic_add_fetch(&slot->losses, 1, __ATOMIC_RELAXED);
        force_reset(UNPROVEN);
        return;
    }
    if (with_metrics)
        metrics[PUBLISH_US] = now_us();
    xb_request_done();
    publishing = TRUE;
    uint32_t control = __atomic_exchange_n(&slot->control, 0, __ATOMIC_ACQ_REL);
    if (control & FORCED)
        force_reset(FORCED);
    RegionPtr residual = &objects->invalid;
    {
        BoxRec visible = { 0, 0, (int)w, (int)h };
        RegionRec screen_clip;
        RegionInit(&screen_clip, &visible, 1);
        RegionIntersect(&dirty, &dirty, &screen_clip);
        RegionIntersect(residual, residual, &screen_clip);
        RegionUninit(&screen_clip);
        check_region(&dirty);
        check_region(residual);
    }
    if (control & PIXELS) {
        flags |= PIXELS;
        RegionCopy(residual, &dirty);
        count = 0;
    }
    if (!(flags & RESET)) {
        BoxPtr chk = RegionRects(residual);
        for (int i = RegionNumRects(residual); i > 0; --i, ++chk) {
            if (!inside(objects, chk->x1, chk->y1, chk->x2 - chk->x1, chk->y2 - chk->y1)) {
                force_reset(UNPROVEN);
                break;
            }
        }
    }
    if (!(flags & RESET) &&
        (RegionBroken(residual) || count + mask_count + RegionNumRects(residual) > limit ||
         !within_budget(residual)))
        force_reset(OVERFLOW);
    if (flags & RESET) {
        count = 0;
        BoxRec full = { 0, 0, w, h };
        RegionReset(residual, &full);
        RegionReset(&dirty, &full);
    }
    if (flags & (RESET | PIXELS)) {
        mask_rows = mask_count = 0;
        nlearns = 0;
        for (unsigned i = 1; i < object_limit(); ++i) {
            Object *o = &objects[i];
            /* Growing the root can reduce the available pixmap budget.
             * No old generation survives a reset on the client. */
            if (o->pix && visible_pixmaps && tracked_bytes <= pixmap_budget()) {
                o->gen = 0;
                invalidate_pixmap(o);
            } else if (flags & RESET) {
                forget(o);
            }
        }
    }
    if (nlearns)
        prepare_learns(RegionNumRects(residual)+mask_count);
    /* One full snapshot always fits, even if the event budget was exhausted. */
    limit = MAX_OPS;
    size_t bytes = 0;
    BoxPtr b = RegionRects(residual);
    for (int i = RegionNumRects(residual); i > 0; --i, ++b) {
        if (!inside(objects, b->x1, b->y1, b->x2 - b->x1, b->y2 - b->y1)) {
            force_reset(UNPROVEN);
            __atomic_add_fetch(&slot->losses, 1, __ATOMIC_RELAXED);
            publishing = FALSE;
            return;
        }
        Op *op = record(XB_PATCH, objects, b);
        screen->GetImage(&root->drawable, op->x, op->y, op->w, op->h,
                         ZPixmap, RGB, (char *)slot->pixels + bytes);
        bytes += op->w * op->h * 4;
    }
    if (nlearns)
        commit_learns();
    memcpy(slot->entries, ops, count * sizeof(Op));
    slot->magic = 0x31434258;
    slot->flags = flags;
    slot->width = w;
    slot->height = h;
    slot->count = count;
    slot->bytes = bytes;
    slot->dirty = area(&dirty);
    slot->examined = examined;
    slot->accepted = accepted;
    slot->rejected = rejected;
    slot->accepted_area = accepted_area;
    slot->rejected_area = rejected_area;
    snapshot_tree(root, bytes);
    if (with_masks && mask_rows) {
        slot->reserved[5] = mask_rows * sizeof(uint32_t);
        memcpy(slot->pixels + bytes + slot->reserved[1], mask_data, slot->reserved[5]);
    }
    if (with_metrics) {
        slot->reserved[6] = 0x31444258; /* XBD1 */
        slot->reserved[7] = sizeof(metrics);
        metrics[READBACK_END_US] = now_us();
        memcpy(slot->pixels + bytes + slot->reserved[1] + slot->reserved[5],
               metrics, sizeof(metrics));
        memset(metrics, 0, sizeof(metrics));
    }
    mask_count = mask_rows = 0;
    RegionEmpty(residual);
    RegionEmpty(&dirty);
    DamageEmpty(objects->damage);
    count = group = examined = accepted = rejected = accepted_area = rejected_area = flags = 0;
    limit = __atomic_load_n(&slot->limit, __ATOMIC_RELAXED);
    if (!limit || limit > MAX_OPS)
        limit = MAX_OPS;
    publishing = FALSE;
    __atomic_store_n(&slot->ready, frame, __ATOMIC_RELEASE);
}

void
xb_boundary(WindowPtr root, Atom property, CARD32 frame)
{
    if (enabled < 0)
        enabled = getenv("XB_CAPTURE_FD") != NULL;
    if (live_memfd >= 0 || !enabled || !frame ||
        strcmp(NameForAtom(property), "_XBRIDGE_TEST_FRAME") ||
        (!slot && !open_slot(root)))
        return;
    publish(root, frame);
}

static unsigned
resolve_dpi(unsigned px, CARD32 mm, unsigned saved, CARD32 last_mm)
{
    if (saved && mm == last_mm)
        return saved;
    if (!last_mm && monitorResolution > 0 && px > 0 &&
        mm == ((uint64_t)px * 254 + (uint64_t)(unsigned)monitorResolution * 5) /
              ((uint64_t)(unsigned)monitorResolution * 10))
        return (unsigned)monitorResolution;
    if (px > 0 && mm > 0) {
        uint64_t dpi = ((uint64_t)px * 254 + (uint64_t)mm * 5) /
                       ((uint64_t)mm * 10);
        if (dpi > 0 && dpi <= UINT16_MAX)
            return (unsigned)dpi;
    }
    return 100;
}

static CARD32
dpi_to_mm(unsigned px, unsigned dpi)
{
    uint64_t mm = ((uint64_t)px * 254 + (uint64_t)dpi * 5) /
                  ((uint64_t)dpi * 10);
    return mm > 0 ? (CARD32)mm : 1;
}

/* Xvfb keeps the original screen pixmap and stride when changing its visible
 * root. Advertise only the selected mode to applications, so independent
 * XRandR requests cannot silently change the capture geometry. All work is
 * done in one DIX dispatch before the next input/capture transaction. */
static Bool
live_size(ScreenPtr screen, unsigned width, unsigned height)
{
    rrScrPrivPtr priv = rrGetScrPriv(screen);
    PixmapPtr backing = screen->GetScreenPixmap(screen);
    if (!priv || !priv->rrScreenSetSize || priv->numCrtcs != 1 ||
        priv->numOutputs != 1 || width < 320 || height < 240 ||
        backing != objects->pix || width > backing->drawable.width ||
        height > backing->drawable.height || slot->ready)
        return FALSE;
    RROutputPtr output = priv->outputs[0];
    RRCrtcPtr crtc = priv->crtcs[0];
    if (output->numModes < 1 || !output->modes || !output->modes[0] ||
        crtc->numOutputs < 0 || crtc->numOutputs > 1 ||
        (crtc->numOutputs == 1 && crtc->outputs[0] != output))
        return FALSE;
    if (width == w && height == h && output->numModes == 1 &&
        crtc->numOutputs == 1 && crtc->mode == output->modes[0] &&
        screen->width > 0 && (unsigned)screen->width == width &&
        screen->height > 0 && (unsigned)screen->height == height) {
        RRScreenSetSizeRange(screen, w, h, w, h);
        return TRUE;
    }
    unsigned cur_w = screen->width > 0 ? (unsigned)screen->width : 0;
    unsigned cur_h = screen->height > 0 ? (unsigned)screen->height : 0;
    unsigned dpi_x = resolve_dpi(cur_w, screen->mmWidth,
                                 screen_dpi_x, last_mm_w);
    unsigned dpi_y = resolve_dpi(cur_h, screen->mmHeight,
                                 screen_dpi_y, last_mm_h);
    char name[32];
    xRRModeInfo info = { .width = width, .height = height };
    info.nameLength = snprintf(name, sizeof(name), "%ux%u", width, height);
    RRModePtr mode = RRModeGet(&info, name);
    if (!mode)
        return FALSE;
    RRModePtr old = output->modes[0];
    RRModePtr old_crtc_mode = crtc->mode;
    int old_crtc_x = crtc->x, old_crtc_y = crtc->y;
    Rotation old_rotation = crtc->rotation;
    int old_num_outputs = crtc->numOutputs;
    CARD16 old_min_w = priv->minWidth, old_min_h = priv->minHeight;
    CARD16 old_max_w = priv->maxWidth, old_max_h = priv->maxHeight;
    /* Pin the previous modes through output, CRTC, and screen-size updates. */
    old->refcnt++;
    if (old_crtc_mode && old_crtc_mode != old)
        old_crtc_mode->refcnt++;
    if (!RROutputSetModes(output, &mode, 1, 1)) {
        RRModeDestroy(mode);
        RRModeDestroy(old);
        if (old_crtc_mode && old_crtc_mode != old)
            RRModeDestroy(old_crtc_mode);
        return FALSE;
    }
    Bool ok = RRCrtcNotify(crtc, mode, 0, 0, RR_Rotate_0, NULL, 1, &output);
    if (ok) {
        RRScreenSetSizeRange(screen, width, height, width, height);
        ok = RRScreenSizeSet(screen, width, height,
                             dpi_to_mm(width, dpi_x), dpi_to_mm(height, dpi_y));
    }
    if (!ok) {
        RRScreenSetSizeRange(screen, old_min_w, old_min_h, old_max_w, old_max_h);
        RRCrtcNotify(crtc, old_crtc_mode, old_crtc_x, old_crtc_y, old_rotation,
                     NULL, old_num_outputs, old_num_outputs ? &output : NULL);
        old->refcnt++;
        if (!RROutputSetModes(output, &old, 1, 1))
            RRModeDestroy(old);
        if (old != mode && !mode->userScreen && mode->refcnt == 1)
            FreeResource(mode->mode.id, RT_NONE);
        RRModeDestroy(old);
        if (old_crtc_mode && old_crtc_mode != old)
            RRModeDestroy(old_crtc_mode);
        return FALSE;
    }
    /* Release the server-created resource when no output uses it. Avoid
     * unbounded mode growth while dragging a local window edge. */
    if (old != mode && !old->userScreen && old->refcnt == 2)
        FreeResource(old->mode.id, RT_NONE);
    RRModeDestroy(old);
    if (old_crtc_mode && old_crtc_mode != old)
        RRModeDestroy(old_crtc_mode);
    screen_dpi_x = dpi_x;
    screen_dpi_y = dpi_y;
    last_mm_w = screen->mmWidth;
    last_mm_h = screen->mmHeight;
    w = width;
    h = height;
    force_reset(FORCED);
    return screen->root->drawable.width == width && screen->root->drawable.height == height;
}

/* The live path has a private, inherited SOCK_SEQPACKET endpoint. An X
 * application cannot publish a frame by setting a property on the root.
 * The slot is only touched on a request; consumed bytes stay immutable
 * until the next request. The supervisor owns the X server lifetime. */
static void
live_notify(int fd, int ready, void *data)
{
    ScreenPtr screen = data;
    uint32_t request[2], response = 0;
    ssize_t n = recv(fd, request, sizeof(request), MSG_DONTWAIT | MSG_TRUNC);
    uint32_t allowed = FORCED | PIXELS | (live_wake >= 0 ? ARM_WAKE : 0);
    if (n != sizeof(request) || (request[0] && (request[1] & ~allowed))) {
        RemoveNotifyFd(fd);
        GiveUp(SIGTERM);
        return;
    }
    WindowPtr root = screen->root;
    wake_armed = FALSE;
    if (!request[0]) {
        if (root && (slot || open_slot(root)) &&
            live_size(screen, request[1] & 0xffff, request[1] >> 16))
            response = request[1];
    } else if (root && (slot || open_slot(root))) {
        __atomic_store_n(&slot->control, request[1] & ~ARM_WAKE, __ATOMIC_RELEASE);
        publish(root, request[0]);
        response = __atomic_load_n(&slot->ready, __ATOMIC_ACQUIRE);
        wake_armed = !!(request[1] & ARM_WAKE);
    }
    if (send(fd, &response, sizeof(response), MSG_NOSIGNAL | MSG_DONTWAIT) !=
        sizeof(response)) {
        RemoveNotifyFd(fd);
        GiveUp(SIGTERM);
    }
}

static void
close_cmsg_fds(struct msghdr *msg)
{
    for (struct cmsghdr *cmsg = CMSG_FIRSTHDR(msg); cmsg;
         cmsg = CMSG_NXTHDR(msg, cmsg)) {
        if (cmsg->cmsg_level != SOL_SOCKET || cmsg->cmsg_type != SCM_RIGHTS)
            continue;
        if (cmsg->cmsg_len < CMSG_LEN(0))
            continue;
        size_t payload = cmsg->cmsg_len - CMSG_LEN(0);
        size_t nfds = payload / sizeof(int);
        const unsigned char *cmsg_data = CMSG_DATA(cmsg);
        for (size_t i = 0; i < nfds; ++i) {
            int rfd;
            memcpy(&rfd, cmsg_data + i * sizeof(int), sizeof(rfd));
            if (rfd >= 0)
                close(rfd);
        }
    }
}

/* Optional one-time transfer on the private SOCK_SEQPACKET channel, before
 * any requests. No filesystem name or inherited display is involved. */
static int
receive_wake(int fd)
{
    union {
        struct cmsghdr align;
        unsigned char data[CMSG_SPACE(sizeof(int))];
    } control;
    char marker;
    struct iovec io = { .iov_base = &marker, .iov_len = 1 };
    struct msghdr msg = { .msg_iov = &io, .msg_iovlen = 1,
                          .msg_control = control.data, .msg_controllen = sizeof(control.data) };
    ssize_t n;
    do {
        n = recvmsg(fd, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
    } while (n < 0 && errno == EINTR);
    if (n < 0)
        return -1;
    if (n != 1 || marker != 'W' || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC))) {
        close_cmsg_fds(&msg);
        return -1;
    }
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    if (!cmsg || cmsg->cmsg_level != SOL_SOCKET || cmsg->cmsg_type != SCM_RIGHTS ||
        cmsg->cmsg_len != CMSG_LEN(sizeof(int)) || CMSG_NXTHDR(&msg, cmsg)) {
        close_cmsg_fds(&msg);
        return -1;
    }
    int result;
    memcpy(&result, CMSG_DATA(cmsg), sizeof(result));
    if (result < 0)
        return -1;
    int descriptor_flags = fcntl(result, F_GETFL);
    int type;
    socklen_t len = sizeof(type);
    if (descriptor_flags >= 0 && (descriptor_flags & O_NONBLOCK) &&
        !getsockopt(result, SOL_SOCKET, SO_TYPE, &type, &len) && type == SOCK_DGRAM)
        return result;
    close(result);
    return -1;
}

static void
xb_reset_state(void)
{
    for (unsigned i = 0; i < MAX_OBJECTS; ++i)
        forget(&objects[i]);
    tracked_bytes = 0;
    nlearns = 0;
    memset(learns, 0, sizeof(learns));
    if (slot) {
        munmap(slot, slot_len);
        slot = NULL;
        slot_len = 0;
    }
    RegionUninit(&dirty);
    RegionNull(&dirty);
    count = group = examined = accepted = rejected = 0;
    accepted_area = rejected_area = 0;
    flags = 0;
    w = h = 0;
    limit = MAX_OPS;
    publishing = FALSE;
    wake_armed = FALSE;
    mask_rows = mask_count = 0;
    memset(&text_batch, 0, sizeof(text_batch));
    span_request = filled_screen = FALSE;
    memset(&line_batch, 0, sizeof(line_batch));
    screen_dpi_x = screen_dpi_y = 0;
    last_mm_w = last_mm_h = 0;
    memset(metrics, 0, sizeof(metrics));
    damage_opcode = damage_minor = 0;
    next_serial = 0;
}

void
xb_init(void)
{
    Bool live = getenv("XB_LIVE_CAPTURE") != NULL;
    Bool capture = live || getenv("XB_CAPTURE_FD") != NULL;
    with_metrics = live && getenv("XB_CAPTURE_METRICS") != NULL;
    with_tree = capture && getenv("XB_SCENE") != NULL;
    if (with_tree && !dixRegisterPrivateKey(&serial_key, PRIVATE_WINDOW,
                                            sizeof(WindowIdentity)))
        FatalError("X-Bridge: could not allocate window identities\n");
    if (with_tree && generation == 1)
        generation = 2;
    visible_pixmaps = capture && getenv("XB_VISIBLE_PIXMAPS") != NULL;
    raster_ops = capture && getenv("XB_RASTER") != NULL;
    with_masks = capture && getenv("XB_MASKS") != NULL;
    root_only = !visible_pixmaps && (with_tree || raster_ops || with_masks ||
                                    live || getenv("XB_ROOT_ONLY") != NULL);
    if (visible_pixmaps && !dixRegisterPrivateKey(&ordinary_key, PRIVATE_PIXMAP, 0))
        FatalError("X-Bridge: could not allocate pixmap identities\n");
}

void
xb_live_init(ScreenPtr screen)
{
    if (!getenv("XB_LIVE_CAPTURE"))
        return;
    if (serverGeneration == 1) {
        /* stdio is used solely for capability transfer at exec. Duplicate to
           private close-on-exec descriptors, then restore stdin/out to /dev/null. */
        live_memfd = fcntl(STDIN_FILENO, F_DUPFD_CLOEXEC, 3);
        live_notify_fd = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
        int nullfd = open("/dev/null", O_RDWR | O_CLOEXEC);
        int type;
        socklen_t len = sizeof(type);
        if (live_memfd < 0 || live_notify_fd < 0 || nullfd < 0 ||
            getsockopt(live_notify_fd, SOL_SOCKET, SO_TYPE, &type, &len) ||
            type != SOCK_SEQPACKET || dup2(nullfd, STDIN_FILENO) == -1 ||
            dup2(nullfd, STDOUT_FILENO) == -1)
            FatalError("X-Bridge: invalid capture descriptors\n");
        close(nullfd);
        if (getenv("XB_IDLE_WAKE") && (live_wake = receive_wake(live_notify_fd)) < 0)
            FatalError("X-Bridge: missing nonblocking wake descriptor\n");
    } else {
        xb_reset_state();
        if (live_memfd < 0 || live_notify_fd < 0)
            FatalError("X-Bridge: invalid capture descriptors\n");
    }
    if (!SetNotifyFd(live_notify_fd, live_notify, X_NOTIFY_READ, screen))
        FatalError("X-Bridge: invalid capture descriptors\n");
    orig_close_screen = screen->CloseScreen;
    screen->CloseScreen = xb_close_screen;
}
