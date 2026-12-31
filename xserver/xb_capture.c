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
#include "propertyst.h"
#include "damage.h"
#include "damagestr.h"
#include "dix.h"
#include "dixstruct.h"
#include "globals.h"
#include <X11/Xatom.h>
#include <X11/Xproto.h>
#include "privates.h"
#include "randrstr.h"
#include "picturestr.h"
#include "glyphstr.h"
#include "xb_abi_limits.h"
#include "xb_capture.h"

#define MAX_OBJECTS XB_MAX_CAPTURE_SURFACES
#define MAX_OPS XB_MAX_OPS
#define MAX_PIXELS XB_MAX_PIXELS
#define MAX_WORK (16U * MAX_PIXELS)
#define MAX_TREE_BYTES (192U * 1024U)
#define MAX_MASK_ROWS (16U * 1024U)
#define MAX_ALPHA_GLYPHS XB_MAX_ALPHA_GLYPHS
#define MAX_ALPHA_GLYPH_BYTES XB_MAX_ALPHA_GLYPH_BYTES
#define MAX_ALPHA_RUN_GLYPHS 256U
#define MAX_ALPHA_HASH 8192U
#define MAX_COMPOSITE_LAYERS XB_MAX_COMPOSITE_LAYERS
#define MAX_LAYER_META_BYTES XB_MAX_LAYER_META_BYTES
#define MAX_LAYER_SECTION_BYTES (XB_RESOURCE_BUDGET + MAX_LAYER_META_BYTES)
#define MAX_LAYER_DROPS 128U
/* The slot is larger than a single XBR2 body. Keep the source and
 * receiver on the same baseline when a scene exceeds the wire limits. */
#define MAX_LAYER_CLIPS 64U
#define MAX_WIRE_BODY (192U * 1024U * 1024U)
#define WIRE_RESERVE (MAX_ALPHA_GLYPH_BYTES + MAX_MASK_ROWS * 4U + \
                      MAX_LAYER_META_BYTES + MAX_OPS * 64U)
#define MAX_TOTAL_LAYER_CLIPS 4096U
#define MAX_NODES 1024
#define MAX_LEARNS 128
#define RESOURCE_BUDGET XB_RESOURCE_BUDGET
#define RGB 0x00ffffffU
#define TAG_XBA1 0x31414258U
#define TAG_XBL1 0x314c4258U
enum { XB_CREATE = 1, XB_DROP, XB_FILL, XB_COPY, XB_MOVE, XB_PATCH, XB_SAVE,
       XB_LOGIC, XB_LINE, XB_GLYPH, XB_ALPHA_GLYPH };
enum { RESET = 1, OVERFLOW = 2, BUSY = 4, FORCED = 8, PIXELS = 16,
       UNPROVEN = 32 };
enum { XB_LAYERS_FALLBACK = 1, XB_LAYERS_ACTIVE = 2 };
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
/* Timer and layer ownership stay on the DIX thread. Never sleep in dispatch. */
static Bool paint_gate, live_layers_armed, movable_layers;
static OsTimerPtr paint_timer;
#define FIRST_PAINT_US 45000U
static Bool split_copies;
static Bool root_only;
static Bool with_tree;
static Bool visible_pixmaps;
static Bool raster_ops;
static Bool with_masks;
static Bool with_alpha_glyphs;
static Bool with_layers;
static Bool fast_layer_read;
static unsigned mask_rows, mask_count;
static uint32_t mask_data[MAX_MASK_ROWS];
/* Frame-local XBA1 alpha glyph staging buffers. */
typedef struct {
    uint32_t offset, hash;
    uint8_t width, height, subpixel;
} AlphaDefMeta;
static unsigned char alpha_defs_buf[MAX_ALPHA_GLYPH_BYTES];
static unsigned char alpha_runs_buf[MAX_ALPHA_GLYPH_BYTES];
static AlphaDefMeta alpha_def_meta[MAX_ALPHA_GLYPHS];
static uint16_t alpha_hash[MAX_ALPHA_HASH]; /* index + 1, 0 = empty */
static uint32_t alpha_defs, alpha_runs, alpha_defs_len, alpha_runs_len;
static uint64_t alpha_work;
/* Tracked redirected top-level composite layers (XB_LAYERS=1). */
typedef struct {
    WindowPtr win;
    PixmapPtr pix;
    uint32_t id, gen;
    Bool opaque, announced;
    uint64_t paint_until;
    Bool held;
    DamagePtr damage;
    RegionRec invalid;
} Layer;
typedef struct {
    uint32_t id, gen;
} LayerDrop;
typedef struct {
    uint32_t id, gen;
    int lx, ly;
    unsigned lw, lh;
    uint8_t opacity;
    Bool opaque;
    uint32_t clip_offset, clip_count;
} PrevLayerScene;
typedef struct {
    WindowPtr win;
    XID wid;
    XID ccw_id;
} AutoRedir;
static AutoRedir auto_redirs[MAX_COMPOSITE_LAYERS];
static Layer layers[MAX_COMPOSITE_LAYERS];
static LayerDrop pending_layer_drops[MAX_LAYER_DROPS];
static PrevLayerScene prev_scene[MAX_COMPOSITE_LAYERS];
static BoxRec prev_scene_clips[MAX_TOTAL_LAYER_CLIPS];
static unsigned prev_scene_count;
static Bool prev_scene_valid;
static unsigned pending_layer_drop_count;
static Bool layers_in_fallback;
static Bool layers_need_fallback;
#define MAX_FALLBACK_WINDOWS 128U
typedef struct {
    WindowPtr win;
    PixmapPtr pix;
    DamagePtr dmg;
    int lx, ly;
    unsigned lw, lh;
    uint8_t opacity;
    Bool opaque;
    Bool active, gone, dirty_damage;
    uint32_t clip_offset, clip_count;
} FallbackWin;
static FallbackWin fallback_wins[MAX_FALLBACK_WINDOWS];
static BoxRec fallback_clips_a[MAX_TOTAL_LAYER_CLIPS];
static BoxRec fallback_clips_b[MAX_TOTAL_LAYER_CLIPS];
static BoxRec *fallback_clips_cur = fallback_clips_a;
static Bool fallback_wins_valid;
static unsigned cur_opcode;
static unsigned suppress_root_depth;
static Bool suppress_root_saved;
static unsigned suppress_move_depth;
static Layer *suppress_move_layer;
static Bool suppress_move_saved;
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

static void
clear_alpha_state(void)
{
    alpha_defs = alpha_runs = alpha_defs_len = alpha_runs_len = 0;
    alpha_work = 0;
    memset(alpha_hash, 0, sizeof(alpha_hash));
}

static Layer *
find_layer_by_pix(PixmapPtr p)
{
    if (!p)
        return NULL;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i)
        if (layers[i].pix == p)
            return &layers[i];
    return NULL;
}

static Layer *
find_layer_by_win(WindowPtr win)
{
    if (!win)
        return NULL;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i)
        if (layers[i].pix && layers[i].win == win)
            return &layers[i];
    return NULL;
}

static Bool
has_any_layer(void)
{
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i)
        if (layers[i].pix)
            return TRUE;
    return FALSE;
}

static void
queue_layer_drop(uint32_t id, uint32_t gen)
{
    if (pending_layer_drop_count >= MAX_LAYER_DROPS) {
        layers_need_fallback = TRUE;
        return;
    }
    pending_layer_drops[pending_layer_drop_count++] = (LayerDrop){ id, gen };
}

static void signal_change(void);
static Bool compute_layer_vis(WindowPtr root, WindowPtr win, PixmapPtr pix,
                              RegionPtr clip_rgn, RegionPtr out_vis, Bool scene);

/* A frame can contain an intermediate WM-owned plate. Walk a bounded
 * subtree; on an ambiguous deep tree let the existing deadline decide. */
static Bool
first_paint_owner(WindowPtr top, int index)
{
    int owner = CLIENT_ID(top->drawable.id);
    WindowPtr node = top->firstChild;
    for (unsigned n = 0; node && n < 32; ++n) {
        if (node->drawable.class != InputOnly) {
            int id = CLIENT_ID(node->drawable.id);
            if (id != owner)
                return id == index;
            if (node->firstChild) {
                node = node->firstChild;
                continue;
            }
        }
        while (node != top && !node->nextSib)
            node = node->parent;
        if (node == top)
            return owner == index;
        node = node->nextSib;
    }
    return !node && owner == index;
}

static Bool
observe_first_paint(Layer *L)
{
    if (!L || !L->paint_until)
        return FALSE;
    /* Map and Configure background fills are not explicit client paints. */
    ClientPtr client = GetCurrentClient();
    if (!client || !((client->majorOp >= X_ClearArea && client->majorOp <= X_ImageText16) ||
                     client->majorOp >= 128) || !first_paint_owner(L->win, client->index))
        return FALSE;
    L->paint_until = 0;
    return TRUE;
}

static void
layer_nonempty(DamagePtr damage, RegionPtr region, void *context)
{
    (void)damage;
    (void)region;
    Layer *L = context;
    if (observe_first_paint(L) || !L || !L->held || !L->paint_until)
        signal_change();
}

static void
fallback_nonempty(DamagePtr damage, RegionPtr region, void *context)
{
    FallbackWin *fw = context;
    (void)damage;
    (void)region;
    if (fw)
        fw->dirty_damage = TRUE;
    signal_change();
}

static void
on_fallback_damage_destroy(DamagePtr dmg, void *closure)
{
    FallbackWin *fw = closure;
    if (!fw || fw->dmg != dmg)
        return;
    fw->dmg = NULL;
    fw->pix = NULL;
    fw->gone = TRUE;
}

static void
forget_fallback_wins(void)
{
    for (unsigned i = 0; i < MAX_FALLBACK_WINDOWS; ++i) {
        DamagePtr dmg = fallback_wins[i].dmg;
        fallback_wins[i] = (FallbackWin){0};
        if (dmg)
            DamageDestroy(dmg);
    }
    fallback_wins_valid = FALSE;
}

static inline uint8_t
mul_un8(uint8_t a, uint8_t b)
{
    uint32_t t = (uint32_t)a * (uint32_t)b + 0x80U;
    return (uint8_t)(((t >> 8) + t) >> 8);
}

static inline uint8_t
over_ch(uint8_t src, uint8_t dst, uint8_t inv_sa)
{
    uint32_t v = (uint32_t)src + mul_un8(dst, inv_sa);
    return (uint8_t)(v > 255U ? 255U : v);
}

static void
on_layer_damage_destroy(DamagePtr dmg, void *closure)
{
    Layer *L = closure;
    if (!L || L->damage != dmg)
        return;
    if (L->pix) {
        size_t sz = (size_t)L->pix->drawable.width * L->pix->drawable.height * 4U;
        if (tracked_bytes >= sz)
            tracked_bytes -= sz;
        else
            tracked_bytes = 0;
    }
    if (L->announced)
        queue_layer_drop(L->id, L->gen);
    RegionUninit(&L->invalid);
    *L = (Layer){0};
}

static void
forget_layer(Layer *L, Bool queue_drop)
{
    if (!L->pix)
        return;
    DamagePtr dmg = L->damage;
    size_t sz = (size_t)L->pix->drawable.width * L->pix->drawable.height * 4U;
    if (tracked_bytes >= sz)
        tracked_bytes -= sz;
    else
        tracked_bytes = 0;
    if (queue_drop && L->announced)
        queue_layer_drop(L->id, L->gen);
    RegionUninit(&L->invalid);
    *L = (Layer){0};
    if (dmg)
        DamageDestroy(dmg);
}

static void
forget_all_layers(Bool queue_drop)
{
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i)
        forget_layer(&layers[i], queue_drop);
    if (!queue_drop)
        pending_layer_drop_count = 0;
}

static AutoRedir *
find_auto_redir_by_win(WindowPtr win)
{
    if (!win)
        return NULL;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i)
        if (auto_redirs[i].win == win && auto_redirs[i].ccw_id != None)
            return &auto_redirs[i];
    return NULL;
}

/* Never free the Composite resource from compSetParentPixmap: its
 * caller still owns the CompWindow. An unmapped window may keep its XID
 * indefinitely, so reclaim idle redirects at the next admission instead. */
static XID
redirect_auto(WindowPtr win)
{
    AutoRedir *slot_for_win = NULL;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
        AutoRedir *ar = &auto_redirs[i];
        if (ar->win && !ar->win->mapped && !ar->win->realized &&
            ar->win->redirectDraw == RedirectDrawNone) {
            AutoRedir stale = *ar;
            *ar = (AutoRedir){0};
            xb_comp_auto_unredirect(stale.win, stale.ccw_id);
        }
        if (!ar->win && !slot_for_win)
            slot_for_win = ar;
    }
    if (!slot_for_win || find_auto_redir_by_win(win))
        return None;
    XID id = xb_comp_auto_redirect(win);
    if (id != None)
        *slot_for_win = (AutoRedir){.win = win, .wid = win->drawable.id, .ccw_id = id};
    return id;
}

Bool
xb_skip_unmap_restore(WindowPtr win)
{
    /* A forced baseline or poll can disarm the gate without ending
     * automatic redirection. Its private pixels still do not belong in ROOT. */
    return with_layers && !layers_in_fallback && !win->realized &&
           win->redirectDraw == RedirectDrawAutomatic && find_auto_redir_by_win(win);
}

void
xb_auto_redir_forget_win(WindowPtr win)
{
    if (!win)
        return;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
        if (auto_redirs[i].win == win)
            auto_redirs[i] = (AutoRedir){0};
    }
}

static Bool
eligible_auto_redir_win(WindowPtr win)
{
    if (!win || !win->parent ||
        win->parent != win->drawable.pScreen->root ||
        win->drawable.class == InputOnly ||
        win->redirectDraw != RedirectDrawNone ||
        win->drawable.depth != 24 ||
        win->drawable.bitsPerPixel != 32)
        return FALSE;
    unsigned bw = (unsigned)win->borderWidth;
    unsigned pw = (unsigned)win->drawable.width + (bw << 1);
    unsigned ph = (unsigned)win->drawable.height + (bw << 1);
    if (win->drawable.width < 2 || win->drawable.height < 2 ||
        pw < 2 || ph < 2 || pw > XB_MAX_SIDE || ph > XB_MAX_SIDE ||
        (size_t)pw * (size_t)ph > MAX_PIXELS)
        return FALSE;
    return TRUE;
}

/* Called by both MapWindow and MapSubwindows, after map requests have
 * been accepted and before RealizeTree makes the window viewable. At this
 * point Composite can install the redirect without recursive validation. */
void
xb_before_realize(WindowPtr win)
{
    if (!live_layers_armed || !slot || publishing || noCompositeExtension ||
        layers_in_fallback || layers_need_fallback || !win || win->realized ||
        win->viewable || !eligible_auto_redir_win(win) || find_auto_redir_by_win(win) ||
        xb_external_compositor_active(win->parent))
        return;
    size_t width = win->drawable.width + 2U * win->borderWidth;
    size_t height = win->drawable.height + 2U * win->borderWidth;
    size_t bytes = width * height * 4U;
    if (bytes > RESOURCE_BUDGET || tracked_bytes > RESOURCE_BUDGET - bytes)
        return;
    redirect_auto(win);
}

static Bool
layer_pixmap_ok(WindowPtr win, PixmapPtr pix)
{
    if (!win || !pix || !objects[0].pix || pix == objects[0].pix)
        return FALSE;
    if (!win->parent || win->parent != win->drawable.pScreen->root ||
        win->drawable.class == InputOnly || win->redirectDraw == RedirectDrawNone)
        return FALSE;
    unsigned d = pix->drawable.depth;
    if ((d != 24 && d != 32) || pix->drawable.bitsPerPixel != 32)
        return FALSE;
    if (pix->drawable.width == 0 || pix->drawable.height == 0 ||
        pix->drawable.width > XB_MAX_SIDE || pix->drawable.height > XB_MAX_SIDE ||
        (size_t)pix->drawable.width * pix->drawable.height > MAX_PIXELS)
        return FALSE;
    return TRUE;
}

static inline Bool
layer_is_opaque(WindowPtr win, PixmapPtr pix)
{
    return (win && win->redirectDraw == RedirectDrawAutomatic) ||
           (pix && pix->drawable.depth == 24);
}

static Layer *
enroll_layer(WindowPtr win, PixmapPtr pix)
{
    if (!layer_pixmap_ok(win, pix) || generation == UINT32_MAX)
        return NULL;
    Bool opaque = layer_is_opaque(win, pix);
    Layer *existing = find_layer_by_pix(pix);
    if (existing) {
        existing->win = win;
        if (existing->opaque != opaque) {
            forget_layer(existing, TRUE);
        } else {
            return existing;
        }
    }
    size_t sz = (size_t)pix->drawable.width * (size_t)pix->drawable.height * 4U;
    if (sz > RESOURCE_BUDGET || tracked_bytes > RESOURCE_BUDGET - sz)
        return NULL;
    Layer *free_slot = NULL;
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
        if (!layers[i].pix) {
            free_slot = &layers[i];
            break;
        }
    }
    if (!free_slot)
        return NULL;
    Bool watch = live_wake >= 0;
    DamagePtr dmg = DamageCreate(watch ? layer_nonempty : NULL, on_layer_damage_destroy,
                                 watch ? DamageReportNonEmpty : DamageReportNone,
                                 FALSE, pix->drawable.pScreen, free_slot);
    if (!dmg)
        return NULL;
    DamageRegister(&pix->drawable, dmg);
    BoxRec full = { 0, 0, pix->drawable.width, pix->drawable.height };
    *free_slot = (Layer){
        .win = win,
        .pix = pix,
        .id = (uint32_t)(free_slot - layers) + 1U,
        .gen = 0,
        .opaque = opaque,
        .announced = FALSE,
        .damage = dmg,
    };
    RegionInit(&free_slot->invalid, &full, 1);
    tracked_bytes += sz;
    return free_slot;
}

static uint8_t
layer_opacity(WindowPtr win)
{
    if (!win || win->redirectDraw == RedirectDrawAutomatic ||
        !win->optional || !win->optional->userProps)
        return 255;
    Atom atom = MakeAtom("_NET_WM_WINDOW_OPACITY",
                         sizeof("_NET_WM_WINDOW_OPACITY") - 1, FALSE);
    if (atom == None)
        return 255;
    for (PropertyPtr prop = win->optional->userProps; prop; prop = prop->next) {
        if (prop->propertyName == atom && prop->type == XA_CARDINAL &&
            prop->format == 32 && prop->size == 1 && prop->data) {
            uint32_t raw;
            memcpy(&raw, prop->data, sizeof(raw));
            return (uint8_t)(raw >> 24);
        }
    }
    return 255;
}

void
xb_layer_alloc(WindowPtr win)
{
    if (!with_layers || !slot || publishing || layers_in_fallback ||
        noCompositeExtension || !win || !win->parent ||
        win->parent != win->drawable.pScreen->root)
        return;
    PixmapPtr pix = win->drawable.pScreen->GetWindowPixmap(win);
    if (!layer_pixmap_ok(win, pix)) {
        if (win->redirectDraw != RedirectDrawNone && win->drawable.class != InputOnly)
            layers_need_fallback = TRUE;
        return;
    }
    Layer *L = enroll_layer(win, pix);
    if (!L)
        layers_need_fallback = TRUE;
    else if (live_layers_armed && !L->announced && find_auto_redir_by_win(win))
        L->paint_until = now_us() + FIRST_PAINT_US;
    signal_change();
}

void
xb_layer_realloc(WindowPtr win, PixmapPtr new_pixmap)
{
    if (!with_layers || !slot || publishing || layers_in_fallback || !win)
        return;
    Layer *old = find_layer_by_win(win);
    uint64_t deadline = old && !old->announced ? old->paint_until : 0;
    if (old && old->pix != new_pixmap)
        forget_layer(old, TRUE);
    if (!win->parent || win->parent != win->drawable.pScreen->root)
        return;
    if (!layer_pixmap_ok(win, new_pixmap)) {
        if (win->redirectDraw != RedirectDrawNone && win->drawable.class != InputOnly)
            layers_need_fallback = TRUE;
        return;
    }
    Layer *L = enroll_layer(win, new_pixmap);
    if (!L)
        layers_need_fallback = TRUE;
    else if (!L->announced)
        L->paint_until = deadline;
    signal_change();
}

void
xb_layer_drop(WindowPtr win)
{
    if (!with_layers || !win)
        return;
    Layer *L = find_layer_by_win(win);
    if (L) {
        forget_layer(L, TRUE);
        signal_change();
    }
}

Bool
xb_comp_suppress_auto_update(WindowPtr win)
{
    if (!with_layers || !slot || publishing || layers_in_fallback ||
        layers_need_fallback || noCompositeExtension || !win ||
        !win->parent || win->parent != win->drawable.pScreen->root ||
        win->redirectDraw != RedirectDrawAutomatic)
        return FALSE;
    if (xb_external_compositor_active(win->parent))
        return FALSE;
    return find_layer_by_win(win) != NULL;
}

void
xb_overlay_auto_layers_for_getimage(DrawablePtr pDraw, int x, int y,
                                    int width, int height, int format,
                                    unsigned long planemask, char *buf,
                                    long stride)
{
    if (!with_layers || !slot || publishing || layers_in_fallback ||
        layers_need_fallback || noCompositeExtension ||
        !pDraw || pDraw->type != DRAWABLE_WINDOW || format != ZPixmap ||
        !buf || width <= 0 || height <= 0 || stride <= 0 ||
        pDraw->depth != 24 || pDraw->bitsPerPixel != 32)
        return;
    ScreenPtr screen = pDraw->pScreen;
    WindowPtr root = screen ? screen->root : NULL;
    if (!root || !objects[0].pix ||
        screen->GetWindowPixmap((WindowPtr)pDraw) != objects[0].pix ||
        xb_external_compositor_active(root))
        return;
    unsigned long pm = planemask & RGB;
    if (!pm)
        return;
    int sx = pDraw->x + x;
    int sy = pDraw->y + y;
    BoxRec req = { sx, sy, sx + width, sy + height };
    RegionRec req_rgn;
    RegionInit(&req_rgn, &req, 1);
    uint32_t row_tmp[256];

    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly ||
            win->redirectDraw != RedirectDrawAutomatic)
            continue;
        Layer *L = find_layer_by_win(win);
        if (!L || !L->pix)
            continue;
        PixmapPtr pix = L->pix;
        if ((pix->drawable.depth != 24 && pix->drawable.depth != 32) ||
            pix->drawable.bitsPerPixel != 32)
            continue;
        RegionRec vis;
        if (!compute_layer_vis(root, win, pix, &req_rgn, &vis, FALSE)) {
            RegionUninit(&vis);
            continue;
        }
        int nrect = RegionNumRects(&vis);
        BoxPtr cb = RegionRects(&vis);
        for (int i = 0; i < nrect; ++i, ++cb) {
            int cw = cb->x2 - cb->x1;
            int ch = cb->y2 - cb->y1;
            int srcx0 = cb->x1 - pix->screen_x;
            int srcy0 = cb->y1 - pix->screen_y;
            if (cw <= 0 || ch <= 0 || srcx0 < 0 || srcy0 < 0 ||
                srcx0 + cw > (int)pix->drawable.width ||
                srcy0 + ch > (int)pix->drawable.height)
                continue;
            for (int ry = 0; ry < ch; ++ry) {
                unsigned char *dst_row = (unsigned char *)buf +
                    (long)(cb->y1 - sy + ry) * stride +
                    (long)(cb->x1 - sx) * 4L;
                int rx = 0;
                while (rx < cw) {
                    int chunk = cw - rx;
                    if (chunk > 256)
                        chunk = 256;
                    screen->GetImage(&pix->drawable, srcx0 + rx, srcy0 + ry,
                                     chunk, 1, ZPixmap, RGB, (char *)row_tmp);
                    unsigned char *dp = dst_row + (size_t)rx * 4U;
                    if (pm == RGB) {
                        for (int px = 0; px < chunk; ++px) {
                            uint32_t dv, sv;
                            memcpy(&dv, dp + (size_t)px * 4U, 4);
                            sv = row_tmp[px];
                            dv = (dv & ~RGB) | (sv & RGB);
                            memcpy(dp + (size_t)px * 4U, &dv, 4);
                        }
                    } else {
                        for (int px = 0; px < chunk; ++px) {
                            uint32_t dv, sv;
                            memcpy(&dv, dp + (size_t)px * 4U, 4);
                            sv = row_tmp[px];
                            dv = (dv & ~(uint32_t)pm) | (sv & (uint32_t)pm);
                            memcpy(dp + (size_t)px * 4U, &dv, 4);
                        }
                    }
                    rx += chunk;
                }
            }
        }
        RegionUninit(&vis);
    }
    RegionUninit(&req_rgn);
}

static inline Bool
shm_row_differs(const unsigned char *src, const unsigned char *dst,
                size_t width_px, Bool mask_alpha)
{
    if (!mask_alpha)
        return memcmp(src, dst, width_px * 4U) != 0;
    size_t i = 0;
    const uint64_t m64 = 0x00ffffff00ffffffULL;
    for (; i + 2U <= width_px; i += 2U) {
        uint64_t sv, dv;
        memcpy(&sv, src + i * 4U, 8);
        memcpy(&dv, dst + i * 4U, 8);
        if ((sv & m64) != (dv & m64))
            return TRUE;
    }
    if (i < width_px) {
        uint32_t sv, dv;
        memcpy(&sv, src + i * 4U, 4);
        memcpy(&dv, dst + i * 4U, 4);
        if ((sv & RGB) != (dv & RGB))
            return TRUE;
    }
    return FALSE;
}

static inline void
shm_copy_row(unsigned char *dst, const unsigned char *src,
             size_t width_px, Bool mask_alpha)
{
    if (!mask_alpha) {
        memcpy(dst, src, width_px * 4U);
        return;
    }
    for (size_t i = 0; i < width_px; ++i) {
        uint32_t sv, dv;
        memcpy(&sv, src + i * 4U, 4);
        memcpy(&dv, dst + i * 4U, 4);
        dv = (dv & ~RGB) | (sv & RGB);
        memcpy(dst + i * 4U, &dv, 4);
    }
}

Bool
xb_shm_put_image_fast(DrawablePtr pDraw, GCPtr pGC, int depth,
                      unsigned int format, int total_w, int total_h,
                      int src_x, int src_y, int src_w, int src_h,
                      int dst_x, int dst_y, char *data)
{
    if (!slot || publishing || !pDraw || !pGC || !data)
        return FALSE;
    if (format != ZPixmap || (depth != 24 && depth != 32) ||
        BitsPerPixel(depth) != 32 || pGC->alu != GXcopy)
        return FALSE;
    if (src_w <= 0 || src_h <= 0 || total_w <= 0 || total_h <= 0 ||
        src_x < 0 || src_y < 0 ||
        src_x + src_w > total_w || src_y + src_h > total_h)
        return FALSE;
    ScreenPtr screen = pDraw->pScreen;
    if (!screen)
        return FALSE;
    PixmapPtr dst_pix = pDraw->type == DRAWABLE_WINDOW ?
        screen->GetWindowPixmap((WindowPtr)pDraw) : (PixmapPtr)pDraw;
    if (!dst_pix || !dst_pix->devPrivate.ptr || dst_pix->devKind <= 0 ||
        dst_pix->drawable.bitsPerPixel != 32 || (dst_pix->devKind & 3) != 0)
        return FALSE;
    Bool is_root = (dst_pix == objects[0].pix);
    Layer *L = is_root ? NULL : find_layer_by_pix(dst_pix);
    if (!is_root && !L)
        return FALSE;
    Bool mask_alpha = (depth == 24 || dst_pix->drawable.depth == 24);
    uint32_t req_pm = mask_alpha ? RGB : 0xffffffffU;
    if ((pGC->planemask & req_pm) != req_pm)
        return FALSE;
    if (!pGC->pCompositeClip || RegionBroken(pGC->pCompositeClip))
        return FALSE;
    if (RegionNumRects(pGC->pCompositeClip) == 0) {
        cur_opcode = 0;
        return TRUE;
    }
    if (RegionNumRects(pGC->pCompositeClip) != 1)
        return FALSE;

    BoxPtr clip = RegionExtents(pGC->pCompositeClip);
    int dst_sx1 = pDraw->x + dst_x;
    int dst_sy1 = pDraw->y + dst_y;
    int dst_sx2 = dst_sx1 + src_w;
    int dst_sy2 = dst_sy1 + src_h;
    int ix1 = max(dst_sx1, (int)clip->x1);
    int iy1 = max(dst_sy1, (int)clip->y1);
    int ix2 = min(dst_sx2, (int)clip->x2);
    int iy2 = min(dst_sy2, (int)clip->y2);
    if (ix1 >= ix2 || iy1 >= iy2) {
        cur_opcode = 0;
        return TRUE;
    }

    int dx1 = ix1 - dst_pix->screen_x;
    int dy1 = iy1 - dst_pix->screen_y;
    int dx2 = ix2 - dst_pix->screen_x;
    int dy2 = iy2 - dst_pix->screen_y;
    if (dx1 < 0 || dy1 < 0 ||
        dx2 > (int)dst_pix->drawable.width ||
        dy2 > (int)dst_pix->drawable.height)
        return FALSE;

    int sx1 = src_x + (ix1 - dst_sx1);
    int sy1 = src_y + (iy1 - dst_sy1);
    int cw = dx2 - dx1;
    int ch = dy2 - dy1;
    if (sx1 < 0 || sy1 < 0 || sx1 + cw > total_w || sy1 + ch > total_h)
        return FALSE;

    size_t src_stride = (size_t)PixmapBytePad(total_w, depth);
    size_t dst_stride = (size_t)dst_pix->devKind;
    if (src_stride == 0 || (src_stride & 3U) != 0)
        return FALSE;

    uintptr_t src_start = (uintptr_t)data;
    uintptr_t src_end = src_start + src_stride * (size_t)total_h;
    uintptr_t dst_start = (uintptr_t)dst_pix->devPrivate.ptr;
    uintptr_t dst_end = dst_start + dst_stride * (size_t)dst_pix->drawable.height;
    if (!(src_end <= dst_start || dst_end <= src_start))
        return FALSE;

    const unsigned char *src_base = (const unsigned char *)data;
    unsigned char *dst_base = (unsigned char *)dst_pix->devPrivate.ptr;
    RegionRec changed_rgn;
    RegionNull(&changed_rgn);
    Bool any_changed = FALSE;

    for (int ty = dy1 & ~63; ty < dy2; ty += 64) {
        int ty1 = max(ty, dy1);
        int ty2 = min(ty + 64, dy2);
        for (int tx = dx1 & ~63; tx < dx2; tx += 64) {
            int tx1 = max(tx, dx1);
            int tx2 = min(tx + 64, dx2);
            size_t tw = (size_t)(tx2 - tx1);
            int first_y = -1, last_y = -1;
            for (int y = ty1; y < ty2; ++y) {
                int sy = sy1 + (y - dy1);
                int sx = sx1 + (tx1 - dx1);
                const unsigned char *sp = src_base + (size_t)sy * src_stride + (size_t)sx * 4U;
                unsigned char *dp = dst_base + (size_t)y * dst_stride + (size_t)tx1 * 4U;
                if (shm_row_differs(sp, dp, tw, mask_alpha)) {
                    shm_copy_row(dp, sp, tw, mask_alpha);
                    if (first_y < 0)
                        first_y = y;
                    last_y = y;
                }
            }
            if (first_y >= 0) {
                BoxRec tbox = { tx1, first_y, tx2, last_y + 1 };
                RegionRec trgn;
                RegionInit(&trgn, &tbox, 1);
                RegionUnion(&changed_rgn, &changed_rgn, &trgn);
                RegionUninit(&trgn);
                any_changed = TRUE;
            }
        }
    }

    /* A black-on-black first SHM image is still a completed paint. */
    if (observe_first_paint(L))
        signal_change();
    if (!any_changed) {
        RegionUninit(&changed_rgn);
        cur_opcode = 0;
        return TRUE;
    }

    if (pDraw->type == DRAWABLE_WINDOW)
        RegionTranslate(&changed_rgn, dst_pix->screen_x, dst_pix->screen_y);
    DamageDamageRegion(pDraw, &changed_rgn);
    RegionUninit(&changed_rgn);
    return TRUE;
}

void
xb_comp_move_notify_begin(WindowPtr win)
{
    if (!with_layers || !slot || publishing || layers_in_fallback || !win)
        return;
    if (suppress_move_depth++ == 0) {
        Layer *L = find_layer_by_win(win);
        if (L && L->damage && L->damage->pDrawable) {
            suppress_move_layer = L;
            suppress_move_saved = TRUE;
            DamageUnregister(L->damage);
        }
    }
}

void
xb_comp_move_notify_end(WindowPtr win)
{
    (void)win;
    if (!suppress_move_depth)
        return;
    if (--suppress_move_depth == 0 && suppress_move_saved) {
        Layer *L = suppress_move_layer;
        suppress_move_layer = NULL;
        suppress_move_saved = FALSE;
        if (L && L->pix && L->damage && !L->damage->pDrawable)
            DamageRegister(&L->pix->drawable, L->damage);
        signal_change();
    }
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
    cur_opcode = opcode;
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

void
xb_composite_auto_begin(WindowPtr win, WindowPtr parent, RegionPtr region)
{
    xb_composite_auto(parent, region);
    if (!with_layers || !slot || publishing || layers_in_fallback ||
        !win || !parent || parent != win->drawable.pScreen->root)
        return;
    if (suppress_root_depth++ == 0) {
        Layer *L = find_layer_by_win(win);
        if (L && objects[0].damage &&
            objects[0].damage->pDrawable) {
            suppress_root_saved = TRUE;
            DamageUnregister(objects[0].damage);
        }
    }
}

void
xb_composite_auto_end(void)
{
    if (!suppress_root_depth)
        return;
    if (--suppress_root_depth == 0 && suppress_root_saved) {
        suppress_root_saved = FALSE;
        if (objects[0].pix && objects[0].damage && !objects[0].damage->pDrawable)
            DamageRegister(&objects[0].pix->drawable, objects[0].damage);
    }
}

static uint32_t
fnv1a(const unsigned char *data, size_t len, uint8_t width, uint8_t height)
{
    uint32_t hash = 2166136261U;
    hash = (hash ^ width) * 16777619U;
    hash = (hash ^ height) * 16777619U;
    for (size_t i = 0; i < len; ++i)
        hash = (hash ^ data[i]) * 16777619U;
    return hash;
}

static void
put_u16_le(unsigned char *dst, uint16_t v)
{
    dst[0] = (unsigned char)(v & 0xffU);
    dst[1] = (unsigned char)((v >> 8) & 0xffU);
}

static void
put_u32_le(unsigned char *dst, uint32_t v)
{
    dst[0] = (unsigned char)(v & 0xffU);
    dst[1] = (unsigned char)((v >> 8) & 0xffU);
    dst[2] = (unsigned char)((v >> 16) & 0xffU);
    dst[3] = (unsigned char)((v >> 24) & 0xffU);
}

void
xb_alpha_glyphs_begin(void)
{
    if (!with_alpha_glyphs || !slot || flags || publishing)
        return;
    xb_request_done();
}

void
xb_alpha_glyphs(CARD8 op, PicturePtr pSrc, PicturePtr pDst,
                PictFormatPtr maskFormat, INT16 xSrc, INT16 ySrc,
                int nlist, GlyphListPtr lists, GlyphPtr *glyphs)
{
    (void)xSrc;
    (void)ySrc;
    if (!with_alpha_glyphs || !slot || flags || publishing)
        return;
    if (op != PictOpOver || !pSrc || !pDst || !maskFormat || nlist <= 0 ||
        !lists || !glyphs)
        return;
    PictFormatShort mf_code = (PictFormatShort)(maskFormat->format |
                                                ((CARD32)maskFormat->depth << 24));
    Bool is_subpixel = FALSE;
    if (mf_code == PICT_a8 && maskFormat->depth == 8 &&
        (PICT_FORMAT_A(mf_code) == 0 || PICT_FORMAT_RGB(mf_code) == 0)) {
        is_subpixel = FALSE;
    } else if (mf_code == PICT_a8r8g8b8 && maskFormat->depth == 32) {
        is_subpixel = TRUE;
    } else {
        return;
    }
    if (pSrc->pDrawable || !pSrc->pSourcePict ||
        pSrc->pSourcePict->type != SourcePictTypeSolidFill ||
        pSrc->alphaMap || pSrc->transform || pSrc->componentAlpha)
        return;
    PictSolidFill *solid = &pSrc->pSourcePict->solidFill;
    if (solid->fullcolor.alpha != 0xffffU)
        return;
    if (!pDst->pDrawable || pDst->pDrawable->type != DRAWABLE_WINDOW ||
        (pDst->format != PICT_x8r8g8b8 && pDst->format != PICT_a8r8g8b8) ||
        pDst->alphaMap || pDst->transform ||
        (!is_subpixel && pDst->componentAlpha) ||
        !pDst->pCompositeClip || RegionBroken(pDst->pCompositeClip) ||
        RegionNumRects(pDst->pCompositeClip) != 1)
        return;

    ScreenPtr pScreen = pDst->pDrawable->pScreen;
    PixmapPtr dst_pix = pScreen->GetWindowPixmap((WindowPtr)pDst->pDrawable);
    if (!dst_pix)
        return;
    Bool is_root = (dst_pix == objects[0].pix);
    Layer *dst_layer = NULL;
    uint32_t dst_id = 0, dst_gen = 1;
    int dst_w = (int)w, dst_h = (int)h;
    DamagePtr dst_dmg = objects[0].damage;
    RegionPtr dst_invalid = &objects[0].invalid;
    if (!is_root) {
        if (!with_layers || layers_in_fallback || layers_need_fallback)
            return;
        dst_layer = find_layer_by_pix(dst_pix);
        if (!dst_layer || !dst_layer->announced || !dst_layer->damage)
            return;
        dst_id = dst_layer->id;
        dst_gen = dst_layer->gen;
        dst_w = (int)dst_pix->drawable.width;
        dst_h = (int)dst_pix->drawable.height;
        dst_dmg = dst_layer->damage;
        dst_invalid = &dst_layer->invalid;
    }
    if (!dst_dmg)
        return;
    RegionPtr damage = DamageRegion(dst_dmg);
    if (!RegionNotEmpty(damage) || RegionBroken(damage))
        return;
    if (count >= limit || alpha_runs >= MAX_OPS)
        return;

    BoxPtr clip_src = RegionExtents(pDst->pCompositeClip);
    int cx1 = clip_src->x1 - dst_pix->screen_x;
    int cy1 = clip_src->y1 - dst_pix->screen_y;
    int cx2 = clip_src->x2 - dst_pix->screen_x;
    int cy2 = clip_src->y2 - dst_pix->screen_y;
    if (cx1 < 0)
        cx1 = 0;
    if (cy1 < 0)
        cy1 = 0;
    if (cx2 > dst_w)
        cx2 = dst_w;
    if (cy2 > dst_h)
        cy2 = dst_h;
    if (cx1 >= cx2 || cy1 >= cy2)
        return;

    int origin_x = pDst->pDrawable->x - dst_pix->screen_x;
    int origin_y = pDst->pDrawable->y - dst_pix->screen_y;

    typedef struct {
        uint16_t index;
        int16_t x, y;
        BoxRec box;
    } StagedGlyph;
    StagedGlyph staged[MAX_ALPHA_RUN_GLYPHS];
    uint16_t inserted_slots[MAX_ALPHA_RUN_GLYPHS];
    unsigned n_staged = 0, n_inserted = 0;
    uint32_t saved_defs = alpha_defs, saved_defs_len = alpha_defs_len;
    uint32_t saved_runs = alpha_runs, saved_runs_len = alpha_runs_len;
    uint64_t saved_work = alpha_work;

    Bool have_run_box = FALSE;
    BoxRec run_box = { 0, 0, 0, 0 };
    int64_t x = 0, y = 0;
    for (int li = 0; li < nlist; ++li) {
        x += lists[li].xOff;
        y += lists[li].yOff;
        int n = lists[li].len;
        for (int gi = 0; gi < n; ++gi) {
            GlyphPtr glyph = *glyphs++;
            if (!glyph)
                goto reject;
            unsigned gw = glyph->info.width;
            unsigned gh = glyph->info.height;
            if (gw == 0 || gh == 0) {
                x += glyph->info.xOff;
                y += glyph->info.yOff;
                continue;
            }
            if (gw > 64 || gh > 64)
                goto reject;
            int64_t px = x - glyph->info.x + origin_x;
            int64_t py = y - glyph->info.y + origin_y;
            if (px < INT16_MIN || px > INT16_MAX || py < INT16_MIN || py > INT16_MAX)
                goto reject;
            BoxRec gbox = { (int)px, (int)py, (int)(px + gw), (int)(py + gh) };
            x += glyph->info.xOff;
            y += glyph->info.yOff;
            if (gbox.x2 <= cx1 || gbox.x1 >= cx2 || gbox.y2 <= cy1 || gbox.y1 >= cy2)
                continue;
            if (n_staged >= MAX_ALPHA_RUN_GLYPHS)
                goto reject;
            BoxRec cbox = {
                max(gbox.x1, cx1), max(gbox.y1, cy1),
                min(gbox.x2, cx2), min(gbox.y2, cy2)
            };
            if (dst_layer && RegionContainsRect(dst_invalid, &cbox) != rgnOUT)
                goto reject;
            /* A8 maskFormat accumulates with PictOpAdd; reject overlaps so
               per-glyph sequential PictOpOver is bit-exact with Pixman. */
            for (unsigned prev = 0; prev < n_staged; ++prev) {
                if (overlap(&gbox, &staged[prev].box))
                    goto reject;
            }
            PicturePtr gpict = GetGlyphPicture(glyph, pScreen);
            if (!gpict || gpict->alphaMap || gpict->transform ||
                !gpict->pDrawable || gpict->pDrawable->type != DRAWABLE_PIXMAP ||
                gpict->pDrawable->width != gw || gpict->pDrawable->height != gh ||
                gpict->pDrawable->pScreen != pScreen)
                goto reject;
            unsigned char packed[64 * 64 * 4];
            size_t alpha_len;
            uint8_t raw_width = (uint8_t)gw;
            if (!is_subpixel) {
                if (gpict->format != PICT_a8 || gpict->componentAlpha ||
                    gpict->pDrawable->depth != 8 || gpict->pDrawable->bitsPerPixel != 8)
                    goto reject;
                int row_stride = PixmapBytePad((int)gw, 8);
                if (row_stride <= 0 || row_stride > 64)
                    goto reject;
                unsigned char tmp[64 * 64];
                pScreen->GetImage(gpict->pDrawable, 0, 0, (int)gw, (int)gh,
                                  ZPixmap, 0xff, (char *)tmp);
                for (unsigned row = 0; row < gh; ++row)
                    memcpy(packed + row * gw, tmp + row * (unsigned)row_stride, gw);
                alpha_len = (size_t)gw * (size_t)gh;
            } else {
                if (gpict->format != PICT_a8r8g8b8 ||
                    (!gpict->componentAlpha && !pDst->componentAlpha) ||
                    gpict->pDrawable->depth != 32 || gpict->pDrawable->bitsPerPixel != 32)
                    goto reject;
                int row_stride = PixmapBytePad((int)gw, 32);
                if (row_stride <= 0 || row_stride > 64 * 4)
                    goto reject;
                unsigned char tmp[64 * 64 * 4];
                pScreen->GetImage(gpict->pDrawable, 0, 0, (int)gw, (int)gh,
                                  ZPixmap, 0xffffffffUL, (char *)tmp);
                size_t row_bytes = (size_t)gw * 4U;
                for (unsigned row = 0; row < gh; ++row)
                    memcpy(packed + row * row_bytes, tmp + row * (unsigned)row_stride, row_bytes);
                alpha_len = row_bytes * (size_t)gh;
                raw_width = (uint8_t)(gw | 0x80U);
            }
            uint32_t hval = fnv1a(packed, alpha_len, raw_width, (uint8_t)gh);
            uint32_t slot_idx = hval & (MAX_ALPHA_HASH - 1U);
            uint16_t found = UINT16_MAX;
            for (unsigned probe = 0; probe < MAX_ALPHA_HASH; ++probe) {
                uint16_t entry = alpha_hash[slot_idx];
                if (!entry)
                    break;
                uint16_t idx = entry - 1U;
                AlphaDefMeta *m = &alpha_def_meta[idx];
                if (m->hash == hval && m->width == gw && m->height == gh &&
                    m->subpixel == (uint8_t)is_subpixel &&
                    !memcmp(alpha_defs_buf + m->offset + 4U, packed, alpha_len)) {
                    found = idx;
                    break;
                }
                slot_idx = (slot_idx + 1U) & (MAX_ALPHA_HASH - 1U);
            }
            if (found == UINT16_MAX) {
                size_t rec_len = 4U + alpha_len;
                if (alpha_defs >= MAX_ALPHA_GLYPHS ||
                    8U + (size_t)alpha_defs_len + rec_len + (size_t)alpha_runs_len +
                        4U + (size_t)(n_staged + 1U) * 6U > MAX_ALPHA_GLYPH_BYTES)
                    goto reject;
                found = (uint16_t)alpha_defs++;
                unsigned char *out = alpha_defs_buf + alpha_defs_len;
                put_u16_le(out, found);
                out[2] = raw_width;
                out[3] = (uint8_t)gh;
                memcpy(out + 4U, packed, alpha_len);
                alpha_def_meta[found] = (AlphaDefMeta){
                    .offset = alpha_defs_len,
                    .hash = hval,
                    .width = (uint8_t)gw,
                    .height = (uint8_t)gh,
                    .subpixel = (uint8_t)is_subpixel,
                };
                alpha_defs_len += (uint32_t)rec_len;
                alpha_hash[slot_idx] = (uint16_t)(found + 1U);
                inserted_slots[n_inserted++] = (uint16_t)slot_idx;
            }
            staged[n_staged++] = (StagedGlyph){
                .index = found,
                .x = (int16_t)px,
                .y = (int16_t)py,
                .box = gbox,
            };
            if (!have_run_box) {
                run_box = cbox;
                have_run_box = TRUE;
            } else {
                run_box.x1 = min(run_box.x1, cbox.x1);
                run_box.y1 = min(run_box.y1, cbox.y1);
                run_box.x2 = max(run_box.x2, cbox.x2);
                run_box.y2 = max(run_box.y2, cbox.y2);
            }
            alpha_work += (uint64_t)(cbox.x2 - cbox.x1) * (uint64_t)(cbox.y2 - cbox.y1);
        }
    }

    if (!n_staged)
        goto reject;
    size_t run_rec_len = 4U + (size_t)n_staged * 6U;
    if (8U + (size_t)alpha_defs_len + (size_t)alpha_runs_len + run_rec_len >
        MAX_ALPHA_GLYPH_BYTES)
        goto reject;

    unsigned char *rout = alpha_runs_buf + alpha_runs_len;
    put_u32_le(rout, n_staged);
    rout += 4U;
    for (unsigned i = 0; i < n_staged; ++i) {
        put_u16_le(rout, staged[i].index);
        put_u16_le(rout + 2U, (uint16_t)staged[i].x);
        put_u16_le(rout + 4U, (uint16_t)staged[i].y);
        rout += 6U;
    }
    alpha_runs_len += (uint32_t)run_rec_len;

    if (is_root) {
        if (nlearns)
            cancel_learns(objects, NULL, damage);
        RegionUnion(&dirty, &dirty, damage);
        check_region(&dirty);
    } else {
        signal_change();
    }
    DamageEmpty(dst_dmg);
    ops[count++] = (Op){
        .kind = XB_ALPHA_GLYPH,
        .dst = dst_id,
        .dgen = dst_gen,
        .src = alpha_runs++,
        .sgen = n_staged,
        .x = (uint32_t)run_box.x1,
        .y = (uint32_t)run_box.y1,
        .w = (uint32_t)(run_box.x2 - run_box.x1),
        .h = (uint32_t)(run_box.y2 - run_box.y1),
        .sx = 0,
        .sy = 0,
        .value = solid->color & RGB,
    };
    return;

reject:
    for (unsigned i = 0; i < n_inserted; ++i)
        alpha_hash[inserted_slots[i]] = 0;
    alpha_defs = saved_defs;
    alpha_defs_len = saved_defs_len;
    alpha_runs = saved_runs;
    alpha_runs_len = saved_runs_len;
    alpha_work = saved_work;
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
    if (with_layers && !layers_in_fallback) {
        for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
            Layer *L = &layers[i];
            if (!L->pix || !L->damage)
                continue;
            RegionPtr r = DamageRegion(L->damage);
            if (RegionBroken(r) || RegionNumRects(r) > MAX_OPS) {
                layers_need_fallback = TRUE;
                DamageEmpty(L->damage);
                continue;
            }
            if (RegionNotEmpty(r)) {
                BoxRec bounds = {
                    0, 0,
                    (int)L->pix->drawable.width,
                    (int)L->pix->drawable.height,
                };
                RegionRec clipped;
                RegionInit(&clipped, &bounds, 1);
                RegionIntersect(&clipped, &clipped, r);
                if (RegionBroken(&clipped) || RegionNumRects(&clipped) > MAX_OPS) {
                    layers_need_fallback = TRUE;
                } else if (RegionNotEmpty(&clipped)) {
                    RegionUnion(&L->invalid, &L->invalid, &clipped);
                    if (RegionBroken(&L->invalid) ||
                        RegionNumRects(&L->invalid) > MAX_OPS)
                        layers_need_fallback = TRUE;
                }
                RegionUninit(&clipped);
                DamageEmpty(L->damage);
            }
        }
    }
    if (with_layers && !noCompositeExtension && wake_armed && objects[0].pix) {
        WindowPtr root = objects[0].pix->drawable.pScreen->root;
        unsigned op = cur_opcode;
        cur_opcode = 0;
        if (root && op) {
            Bool ext_comp = xb_external_compositor_active(root);
            if (ext_comp && (!layers_in_fallback || fallback_wins_valid)) {
                signal_change();
            } else if (!ext_comp && layers_in_fallback &&
                       (op == X_ConfigureWindow || op == X_MapWindow ||
                        op == X_UnmapWindow || op == X_CirculateWindow ||
                        op == X_ChangeProperty || op == X_ReparentWindow ||
                        op == X_DestroyWindow || op == X_DestroySubwindows ||
                        op == X_CreateWindow || op >= 128)) {
                signal_change();
            } else if (!ext_comp && !layers_in_fallback &&
                       (has_any_layer() || prev_scene_count > 0) &&
                       (op == X_ConfigureWindow || op == X_MapWindow ||
                        op == X_UnmapWindow || op == X_CirculateWindow ||
                        op == X_ChangeProperty || op == X_ReparentWindow ||
                        op == X_DestroyWindow || op == X_DestroySubwindows ||
                        op == X_CreateWindow || op >= 128)) {
                ScreenPtr screen = root->drawable.pScreen;
                BoxRec screen_box = { 0, 0, (int)w, (int)h };
                RegionRec screen_rgn;
                RegionInit(&screen_rgn, &screen_box, 1);
                unsigned vis_idx = 0;
                Bool dirty_scene = FALSE;
                for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
                    if (!win->viewable || win->drawable.class == InputOnly)
                        continue;
                    if (win->redirectDraw == RedirectDrawNone) {
                        if (eligible_auto_redir_win(win)) {
                            dirty_scene = TRUE;
                            break;
                        }
                        continue;
                    }
                    PixmapPtr pix = screen->GetWindowPixmap(win);
                    Layer *L = find_layer_by_pix(pix);
                    if (L && L->held)
                        continue;
                    if (!L) {
                        dirty_scene = TRUE;
                        break;
                    }
                    RegionRec vis;
                    if (!compute_layer_vis(root, win, pix, &screen_rgn, &vis, TRUE)) {
                        RegionUninit(&vis);
                        dirty_scene = TRUE;
                        break;
                    }
                    int nclip = RegionNumRects(&vis);
                    if (nclip == 0) {
                        RegionUninit(&vis);
                        continue;
                    }
                    if (!prev_scene_valid || vis_idx >= prev_scene_count) {
                        RegionUninit(&vis);
                        dirty_scene = TRUE;
                        break;
                    }
                    const PrevLayerScene *prev = &prev_scene[vis_idx++];
                    uint8_t opacity = layer_opacity(win);
                    if (prev->id != L->id || prev->gen != L->gen ||
                        prev->lx != pix->screen_x || prev->ly != pix->screen_y ||
                        prev->lw != pix->drawable.width || prev->lh != pix->drawable.height ||
                        prev->opacity != opacity || prev->opaque != L->opaque ||
                        prev->clip_count != (uint32_t)nclip ||
                        memcmp(RegionRects(&vis), &prev_scene_clips[prev->clip_offset],
                               (size_t)nclip * sizeof(BoxRec)) != 0) {
                        RegionUninit(&vis);
                        dirty_scene = TRUE;
                        break;
                    }
                    RegionUninit(&vis);
                }
                RegionUninit(&screen_rgn);
                if (dirty_scene || !prev_scene_valid || vis_idx != prev_scene_count)
                    signal_change();
            }
        }
    }
    cur_opcode = 0;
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
    if (with_alpha_glyphs)
        len += MAX_ALPHA_GLYPH_BYTES;
    if (with_layers)
        len += MAX_LAYER_SECTION_BYTES;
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
    uint64_t work = area(residual) + alpha_work, allocated = 0, scratch = 0;
    uint32_t last_group = 0;
    for (unsigned i = 0; i < count; ++i) {
        const Op *op = &ops[i];
        if (op->kind == XB_ALPHA_GLYPH)
            continue;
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

static Bool
compute_layer_vis(WindowPtr root, WindowPtr win, PixmapPtr pix,
                  RegionPtr clip_rgn, RegionPtr out_vis, Bool scene)
{
    ScreenPtr screen = root->drawable.pScreen;
    RegionNull(out_vis);
    RegionIntersect(out_vis, &win->borderSize, clip_rgn);
    BoxRec pbox = {
        pix->screen_x, pix->screen_y,
        pix->screen_x + (int)pix->drawable.width,
        pix->screen_y + (int)pix->drawable.height,
    };
    RegionRec prgn;
    RegionInit(&prgn, &pbox, 1);
    RegionIntersect(out_vis, out_vis, &prgn);
    RegionUninit(&prgn);
    if (RegionBroken(out_vis))
        return FALSE;
    Bool own_shape = scene && movable_layers && win->redirectDraw == RedirectDrawAutomatic;
    Bool covered = FALSE;
    for (WindowPtr above = root->firstChild; above && above != win; above = above->nextSib) {
        if (!above->viewable || above->drawable.class == InputOnly)
            continue;
        /* A deferred layer must not punch a hole in its siblings. Real
         * GetImage and fallback composition still see the actual X tree. */
        if (scene && above->redirectDraw == RedirectDrawAutomatic) {
            Layer *L = find_layer_by_win(above);
            if (L && L->held)
                continue;
        }
        Bool occludes = (above->redirectDraw != RedirectDrawManual);
        if (!occludes) {
            PixmapPtr apix = screen->GetWindowPixmap(above);
            if (apix && apix->drawable.depth == 24 && layer_opacity(above) == 255)
                occludes = TRUE;
        }
        if (occludes) {
            if (own_shape && (above->redirectDraw != RedirectDrawAutomatic ||
                              !find_layer_by_win(above)))
                own_shape = FALSE;
            covered = TRUE;
            RegionSubtract(out_vis, out_vis, &above->borderSize);
            if (RegionBroken(out_vis))
                return FALSE;
        }
    }
    /* Publish only visible layers. With an all-automatic stack the client
     * composites opaque layers back to front, so each one can carry its
     * actual shape instead of a hole at the last position of its siblings.
     * This never adds a hidden layer or reads any additional pixmap bytes. */
    if (own_shape && covered && RegionNotEmpty(out_vis)) {
        RegionIntersect(out_vis, &win->borderSize, clip_rgn);
        RegionInit(&prgn, &pbox, 1);
        RegionIntersect(out_vis, out_vis, &prgn);
        RegionUninit(&prgn);
        if (RegionBroken(out_vis))
            return FALSE;
    }
    return TRUE;
}

/* Bound the whole XBL1 section, including patch metadata. Reserve the
 * worst case for masks, glyphs and the expansion of op headers. */
static size_t
layer_wire_budget(size_t root_bytes)
{
    size_t cap = MAX_WIRE_BODY - WIRE_RESERVE;
    return root_bytes < cap ? cap - root_bytes : 0;
}

static Bool
prepare_auto_redirects(WindowPtr root)
{
    if (!with_layers || noCompositeExtension || layers_in_fallback ||
        layers_need_fallback || !root || xb_external_compositor_active(root))
        return FALSE;
    ScreenPtr screen = root->drawable.pScreen;
    unsigned eligible_count = 0;
    size_t budget = tracked_bytes;
    WindowPtr to_redir[MAX_COMPOSITE_LAYERS];
    unsigned n_to_redir = 0;

    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly)
            continue;
        size_t sz = 0;
        Bool push_redir = FALSE;
        if (win->redirectDraw == RedirectDrawNone) {
            if (!eligible_auto_redir_win(win))
                continue;
            unsigned bw = (unsigned)win->borderWidth;
            unsigned pw = (unsigned)win->drawable.width + (bw << 1);
            unsigned ph = (unsigned)win->drawable.height + (bw << 1);
            sz = (size_t)pw * (size_t)ph * 4U;
            push_redir = TRUE;
        } else {
            PixmapPtr pix = screen->GetWindowPixmap(win);
            if (!layer_pixmap_ok(win, pix)) {
                layers_need_fallback = TRUE;
                return FALSE;
            }
            if (!find_layer_by_pix(pix))
                sz = (size_t)pix->drawable.width * (size_t)pix->drawable.height * 4U;
        }
        if (eligible_count >= MAX_COMPOSITE_LAYERS ||
            (push_redir && n_to_redir >= MAX_COMPOSITE_LAYERS)) {
            layers_need_fallback = TRUE;
            return FALSE;
        }
        if (sz > 0) {
            if (sz > RESOURCE_BUDGET || budget > RESOURCE_BUDGET - sz) {
                layers_need_fallback = TRUE;
                return FALSE;
            }
            budget += sz;
        }
        ++eligible_count;
        if (push_redir)
            to_redir[n_to_redir++] = win;
    }

    for (unsigned i = 0; i < n_to_redir; ++i) {
        WindowPtr win = to_redir[i];
        XID ccw_id = redirect_auto(win);
        if (ccw_id == None || win->redirectDraw != RedirectDrawAutomatic) {
            if (ccw_id != None) {
                xb_auto_redir_forget_win(win);
                xb_comp_auto_unredirect(win, ccw_id);
            }
            layers_need_fallback = TRUE;
            return FALSE;
        }
        PixmapPtr pix = screen->GetWindowPixmap(win);
        if (!enroll_layer(win, pix)) {
            layers_need_fallback = TRUE;
            return FALSE;
        }
    }
    return TRUE;
}

static void
flush_and_unredirect_auto_layers(WindowPtr root)
{
    typedef struct {
        WindowPtr win;
        XID wid;
    } SavedWin;
    SavedWin saved_auto[MAX_COMPOSITE_LAYERS];
    unsigned n_saved_auto = 0;
    AutoRedir saved_redirs[MAX_COMPOSITE_LAYERS];
    unsigned n_saved_redirs = 0;

    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
        if (layers[i].pix && layers[i].win &&
            layers[i].win->redirectDraw == RedirectDrawAutomatic) {
            saved_auto[n_saved_auto++] = (SavedWin){
                .win = layers[i].win,
                .wid = layers[i].win->drawable.id,
            };
        }
        if (auto_redirs[i].win && auto_redirs[i].ccw_id != None) {
            saved_redirs[n_saved_redirs++] = auto_redirs[i];
            auto_redirs[i] = (AutoRedir){0};
        }
    }

    forget_all_layers(FALSE);
    layers_in_fallback = TRUE;

    for (unsigned i = 0; i < n_saved_redirs; ++i) {
        WindowPtr found = NULL;
        if (dixLookupWindow(&found, saved_redirs[i].wid, serverClient,
                            DixReadAccess) == Success &&
            found == saved_redirs[i].win) {
            xb_comp_auto_unredirect(found, saved_redirs[i].ccw_id);
        }
    }
    if (root && !xb_external_compositor_active(root)) {
        for (unsigned i = 0; i < n_saved_auto; ++i) {
            WindowPtr found = NULL;
            if (dixLookupWindow(&found, saved_auto[i].wid, serverClient,
                                DixReadAccess) == Success &&
                found == saved_auto[i].win &&
                found->viewable &&
                found->redirectDraw == RedirectDrawAutomatic) {
                xb_comp_flush_auto_layer(found);
            }
        }
    }
}

static Bool
layers_can_resume(WindowPtr root)
{
    ScreenPtr screen = root->drawable.pScreen;
    unsigned visible_redir = 0;
    size_t budget = tracked_bytes;
    size_t wire = layer_wire_budget((size_t)w * h * 4U);
    BoxRec box = { 0, 0, (int)w, (int)h };
    RegionRec clip;
    RegionInit(&clip, &box, 1);
    Bool ok = FALSE;
    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly)
            continue;
        size_t sz = 0;
        int nclip = 0;
        if (win->redirectDraw == RedirectDrawNone) {
            if (!eligible_auto_redir_win(win))
                continue;
            unsigned bw = (unsigned)win->borderWidth;
            unsigned pw = (unsigned)win->drawable.width + (bw << 1);
            unsigned ph = (unsigned)win->drawable.height + (bw << 1);
            sz = (size_t)pw * (size_t)ph * 4U;
            nclip = 1;
        } else {
            PixmapPtr pix = screen->GetWindowPixmap(win);
            if (!layer_pixmap_ok(win, pix))
                goto done;
            sz = (size_t)pix->drawable.width * pix->drawable.height * 4U;
            RegionRec vis;
            Bool valid = compute_layer_vis(root, win, pix, &clip, &vis, FALSE);
            nclip = valid ? RegionNumRects(&vis) : -1;
            RegionUninit(&vis);
            if (nclip < 0 || (unsigned)nclip > MAX_LAYER_CLIPS)
                goto done;
        }
        if (++visible_redir > MAX_COMPOSITE_LAYERS)
            goto done;
        if (sz > RESOURCE_BUDGET || budget > RESOURCE_BUDGET - sz)
            goto done;
        budget += sz;
        if (nclip) {
            size_t bytes = sz + 20U + 24U + 36U + (size_t)nclip * 16U;
            if (wire < bytes)
                goto done;
            wire -= bytes;
        }
    }
    ok = wire >= 16U;
done:
    RegionUninit(&clip);
    return ok;
}

static void
union_box_list(RegionPtr dst, const BoxRec *boxes, uint32_t count_boxes)
{
    for (uint32_t i = 0; i < count_boxes; ++i) {
        RegionRec r;
        RegionInit(&r, (BoxPtr)&boxes[i], 1);
        RegionUnion(dst, dst, &r);
        RegionUninit(&r);
    }
}

/* While standalone fallback is active (no external compositor), track every
 * viewable RedirectDrawManual top-level window's damage, geometry, shape,
 * stacking, and opacity into root `dirty`/`residual` so incremental updates
 * and Idle stay exact without looping full-screen RESETs. */
static void
sync_fallback_wins(WindowPtr root, RegionPtr residual, Bool diff_into_dirty)
{
    ScreenPtr screen = root->drawable.pScreen;
    BoxRec screen_box = { 0, 0, (int)w, (int)h };
    RegionRec screen_rgn;
    RegionInit(&screen_rgn, &screen_box, 1);
    BoxRec *next_clips = (fallback_clips_cur == fallback_clips_a)
        ? fallback_clips_b : fallback_clips_a;
    uint32_t next_clip_cursor = 0;
    Bool matched[MAX_FALLBACK_WINDOWS] = {0};
    Bool overflow = FALSE;

    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly ||
            win->redirectDraw != RedirectDrawManual)
            continue;
        PixmapPtr pix = screen->GetWindowPixmap(win);
        if (!pix || (pix->drawable.depth != 24 && pix->drawable.depth != 32) ||
            pix->drawable.bitsPerPixel != 32 ||
            !pix->drawable.width || !pix->drawable.height) {
            overflow = TRUE;
            continue;
        }
        RegionRec vis;
        if (!compute_layer_vis(root, win, pix, &screen_rgn, &vis, FALSE)) {
            RegionUninit(&vis);
            overflow = TRUE;
            continue;
        }
        int nclip = RegionNumRects(&vis);
        uint8_t opacity = layer_opacity(win);
        Bool opaque = (pix->drawable.depth == 24);
        int idx = -1;
        for (unsigned i = 0; i < MAX_FALLBACK_WINDOWS; ++i) {
            if (fallback_wins[i].active && !fallback_wins[i].gone &&
                fallback_wins[i].win == win) {
                idx = (int)i;
                break;
            }
        }
        if (idx < 0) {
            for (unsigned i = 0; i < MAX_FALLBACK_WINDOWS; ++i) {
                if (!fallback_wins[i].active) {
                    idx = (int)i;
                    break;
                }
            }
            if (idx < 0 || next_clip_cursor + (uint32_t)nclip > MAX_TOTAL_LAYER_CLIPS) {
                RegionUninit(&vis);
                overflow = TRUE;
                continue;
            }
            FallbackWin *fw = &fallback_wins[idx];
            DamagePtr dmg = DamageCreate(fallback_nonempty, on_fallback_damage_destroy,
                                         DamageReportNonEmpty, FALSE, screen, fw);
            if (!dmg) {
                RegionUninit(&vis);
                overflow = TRUE;
                continue;
            }
            DamageRegister(&pix->drawable, dmg);
            *fw = (FallbackWin){
                .win = win,
                .pix = pix,
                .dmg = dmg,
                .lx = pix->screen_x,
                .ly = pix->screen_y,
                .lw = pix->drawable.width,
                .lh = pix->drawable.height,
                .opacity = opacity,
                .opaque = opaque,
                .active = TRUE,
                .clip_offset = next_clip_cursor,
                .clip_count = (uint32_t)nclip,
            };
            if (nclip > 0) {
                memcpy(&next_clips[next_clip_cursor], RegionRects(&vis),
                       (size_t)nclip * sizeof(BoxRec));
                next_clip_cursor += (uint32_t)nclip;
            }
            if (diff_into_dirty && RegionNotEmpty(&vis)) {
                RegionUnion(&dirty, &dirty, &vis);
                RegionUnion(residual, residual, &vis);
            }
            matched[idx] = TRUE;
            RegionUninit(&vis);
            continue;
        }
        FallbackWin *fw = &fallback_wins[idx];
        matched[idx] = TRUE;
        if (fw->pix != pix) {
            DamagePtr old_dmg = fw->dmg;
            fw->dmg = NULL;
            if (old_dmg)
                DamageDestroy(old_dmg);
            fw->dmg = DamageCreate(fallback_nonempty, on_fallback_damage_destroy,
                                   DamageReportNonEmpty, FALSE, screen, fw);
            if (!fw->dmg) {
                fw->pix = NULL;
                fw->gone = TRUE;
                RegionUninit(&vis);
                overflow = TRUE;
                continue;
            }
            DamageRegister(&pix->drawable, fw->dmg);
            fw->pix = pix;
            fw->dirty_damage = TRUE;
        }
        Bool geom_changed = (fw->lx != pix->screen_x || fw->ly != pix->screen_y ||
                             fw->lw != pix->drawable.width || fw->lh != pix->drawable.height ||
                             fw->opacity != opacity || fw->opaque != opaque ||
                             fw->clip_count != (uint32_t)nclip);
        if (!geom_changed && nclip > 0) {
            if (memcmp(RegionRects(&vis), &fallback_clips_cur[fw->clip_offset],
                       (size_t)nclip * sizeof(BoxRec)) != 0)
                geom_changed = TRUE;
        }
        if (diff_into_dirty && geom_changed) {
            if (fw->clip_count > 0) {
                union_box_list(&dirty, &fallback_clips_cur[fw->clip_offset], fw->clip_count);
                union_box_list(residual, &fallback_clips_cur[fw->clip_offset], fw->clip_count);
            }
            if (RegionNotEmpty(&vis)) {
                RegionUnion(&dirty, &dirty, &vis);
                RegionUnion(residual, residual, &vis);
            }
        }
        if (fw->dmg) {
            RegionPtr dr = DamageRegion(fw->dmg);
            if (RegionBroken(dr)) {
                if (diff_into_dirty && RegionNotEmpty(&vis)) {
                    RegionUnion(&dirty, &dirty, &vis);
                    RegionUnion(residual, residual, &vis);
                }
                DamageEmpty(fw->dmg);
            } else if (RegionNotEmpty(dr)) {
                if (diff_into_dirty && RegionNotEmpty(&vis)) {
                    RegionRec shifted;
                    RegionNull(&shifted);
                    RegionCopy(&shifted, dr);
                    RegionTranslate(&shifted, pix->screen_x, pix->screen_y);
                    RegionIntersect(&shifted, &shifted, &vis);
                    if (RegionNotEmpty(&shifted)) {
                        RegionUnion(&dirty, &dirty, &shifted);
                        RegionUnion(residual, residual, &shifted);
                    }
                    RegionUninit(&shifted);
                }
                DamageEmpty(fw->dmg);
            }
            fw->dirty_damage = FALSE;
        }
        if (next_clip_cursor + (uint32_t)nclip > MAX_TOTAL_LAYER_CLIPS) {
            overflow = TRUE;
            fw->clip_offset = 0;
            fw->clip_count = 0;
        } else {
            fw->clip_offset = next_clip_cursor;
            fw->clip_count = (uint32_t)nclip;
            if (nclip > 0) {
                memcpy(&next_clips[next_clip_cursor], RegionRects(&vis),
                       (size_t)nclip * sizeof(BoxRec));
                next_clip_cursor += (uint32_t)nclip;
            }
        }
        fw->lx = pix->screen_x;
        fw->ly = pix->screen_y;
        fw->lw = pix->drawable.width;
        fw->lh = pix->drawable.height;
        fw->opacity = opacity;
        fw->opaque = opaque;
        RegionUninit(&vis);
    }

    for (unsigned i = 0; i < MAX_FALLBACK_WINDOWS; ++i) {
        FallbackWin *fw = &fallback_wins[i];
        if (!fw->active || matched[i])
            continue;
        if (diff_into_dirty && fw->clip_count > 0) {
            union_box_list(&dirty, &fallback_clips_cur[fw->clip_offset], fw->clip_count);
            union_box_list(residual, &fallback_clips_cur[fw->clip_offset], fw->clip_count);
        }
        DamagePtr dmg = fw->dmg;
        *fw = (FallbackWin){0};
        if (dmg)
            DamageDestroy(dmg);
    }
    fallback_clips_cur = next_clips;
    fallback_wins_valid = !overflow;
    if (diff_into_dirty && overflow) {
        RegionReset(&dirty, &screen_box);
        RegionReset(residual, &screen_box);
    }
    if (diff_into_dirty) {
        check_region(&dirty);
        check_region(residual);
    }
    RegionUninit(&screen_rgn);
}

static void
composite_manual_layers_into_box(WindowPtr root, const BoxRec *box, unsigned char *dst_buf)
{
    if (!with_layers || noCompositeExtension || xb_external_compositor_active(root))
        return;
    ScreenPtr screen = root->drawable.pScreen;
    int bw = box->x2 - box->x1;
    int bh = box->y2 - box->y1;
    if (bw <= 0 || bh <= 0)
        return;
    RegionRec box_rgn;
    RegionInit(&box_rgn, (BoxPtr)box, 1);
    unsigned char row_tmp[256 * 4];

    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly ||
            win->redirectDraw != RedirectDrawManual)
            continue;
        PixmapPtr pix = screen->GetWindowPixmap(win);
        if (!pix || (pix->drawable.depth != 24 && pix->drawable.depth != 32) ||
            pix->drawable.bitsPerPixel != 32 ||
            !pix->drawable.width || !pix->drawable.height)
            continue;
        uint8_t opacity = layer_opacity(win);
        if (!opacity)
            continue;
        RegionRec vis;
        if (!compute_layer_vis(root, win, pix, &box_rgn, &vis, FALSE)) {
            RegionUninit(&vis);
            continue;
        }
        if (!RegionNotEmpty(&vis)) {
            RegionUninit(&vis);
            continue;
        }
        Bool opaque = (pix->drawable.depth == 24);
        unsigned long pm = opaque ? RGB : 0xffffffffUL;
        int nrect = RegionNumRects(&vis);
        BoxPtr cb = RegionRects(&vis);
        for (int i = 0; i < nrect; ++i, ++cb) {
            int cw = cb->x2 - cb->x1;
            int ch = cb->y2 - cb->y1;
            int sx0 = cb->x1 - pix->screen_x;
            int sy0 = cb->y1 - pix->screen_y;
            if (cw <= 0 || ch <= 0 || sx0 < 0 || sy0 < 0 ||
                sx0 + cw > (int)pix->drawable.width ||
                sy0 + ch > (int)pix->drawable.height)
                continue;
            for (int ry = 0; ry < ch; ++ry) {
                unsigned char *dst_row = dst_buf +
                    ((size_t)(cb->y1 - box->y1 + ry) * (size_t)bw +
                     (size_t)(cb->x1 - box->x1)) * 4U;
                if (opaque && opacity == 255) {
                    screen->GetImage(&pix->drawable, sx0, sy0 + ry, cw, 1,
                                     ZPixmap, RGB, (char *)dst_row);
                    for (int px = 0; px < cw; ++px)
                        dst_row[px * 4 + 3] = 0xff;
                    continue;
                }
                int rx = 0;
                while (rx < cw) {
                    int chunk = cw - rx;
                    if (chunk > 256)
                        chunk = 256;
                    screen->GetImage(&pix->drawable, sx0 + rx, sy0 + ry, chunk, 1,
                                     ZPixmap, pm, (char *)row_tmp);
                    unsigned char *d = dst_row + (size_t)rx * 4U;
                    for (int px = 0; px < chunk; ++px) {
                        unsigned char *s = row_tmp + (size_t)px * 4U;
                        unsigned char *dp = d + (size_t)px * 4U;
                        uint8_t sa = opaque ? 255U : s[3];
                        if (opacity == 255) {
                            if (sa == 255) {
                                dp[0] = s[0];
                                dp[1] = s[1];
                                dp[2] = s[2];
                                dp[3] = 255;
                            } else if (sa || s[0] || s[1] || s[2]) {
                                uint8_t inv = (uint8_t)(255U - sa);
                                dp[0] = over_ch(s[0], dp[0], inv);
                                dp[1] = over_ch(s[1], dp[1], inv);
                                dp[2] = over_ch(s[2], dp[2], inv);
                                dp[3] = over_ch(sa, dp[3], inv);
                            }
                        } else if (sa || s[0] || s[1] || s[2]) {
                            uint8_t sb = mul_un8(s[0], opacity);
                            uint8_t sg = mul_un8(s[1], opacity);
                            uint8_t sr = mul_un8(s[2], opacity);
                            uint8_t ssa = mul_un8(sa, opacity);
                            uint8_t inv = (uint8_t)(255U - ssa);
                            dp[0] = over_ch(sb, dp[0], inv);
                            dp[1] = over_ch(sg, dp[1], inv);
                            dp[2] = over_ch(sr, dp[2], inv);
                            dp[3] = over_ch(ssa, dp[3], inv);
                        }
                    }
                    rx += chunk;
                }
            }
        }
        RegionUninit(&vis);
    }
    RegionUninit(&box_rgn);
}

static void
reset_publish_objects(void)
{
    mask_rows = mask_count = 0;
    clear_alpha_state();
    nlearns = 0;
    if (with_layers) {
        forget_all_layers(FALSE);
        layers_need_fallback = FALSE;
        prev_scene_valid = FALSE;
        prev_scene_count = 0;
    }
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

static void
restart_layers(RegionPtr residual, Bool fallback)
{
    BoxRec full = { 0, 0, w, h };
    WindowPtr root = objects[0].pix ? objects[0].pix->drawable.pScreen->root : NULL;
    force_reset(UNPROVEN);
    if (fallback && with_layers)
        flush_and_unredirect_auto_layers(root);
    reset_publish_objects();
    layers_in_fallback = fallback;
    count = 0;
    RegionReset(residual, &full);
    RegionReset(&dirty, &full);
}

static void
set_layer_fallback_headers(uint32_t layer_flags)
{
    /* External compositors still allow root glyphs. XBA1 is independent
     * of XBL1 and was already cleared by snapshot_tree on a RESET. */
    slot->reserved[11] = 0;
    slot->reserved[12] = 0;
    slot->reserved[13] = 0;
    slot->reserved[14] = layer_flags;
}

/* Xvfb's redirected pixmaps are CPU-backed. Fold plane masking and the
 * opaque alpha byte into the one unavoidable copy to the XBL1 slot. The
 * section can be unaligned after glyph data, so use memcpy for word access.
 * Caller has checked the rectangle against the live pixmap dimensions. */
static Bool
read_opaque_layer(const Layer *layer, const BoxRec *box, unsigned char *out)
{
    PixmapPtr pix = layer->pix;
    if (!fast_layer_read || IMAGE_BYTE_ORDER != LSBFirst ||
        !layer->opaque || !pix->devPrivate.ptr ||
        pix->drawable.bitsPerPixel != 32 ||
        (pix->drawable.depth != 24 && pix->drawable.depth != 32) ||
        pix->devKind < (int)pix->drawable.width * 4 || (pix->devKind & 3))
        return FALSE;
    size_t stride = (size_t)pix->devKind;
    size_t row_bytes = (size_t)(box->x2 - box->x1) * 4U;
    const unsigned char *base = pix->devPrivate.ptr;
    for (int y = box->y1; y < box->y2; ++y) {
        const unsigned char *src = base + (size_t)y * stride + (size_t)box->x1 * 4U;
        for (size_t off = 0; off < row_bytes; off += 4) {
            uint32_t pixel;
            memcpy(&pixel, src + off, sizeof(pixel));
            pixel |= 0xff000000U;
            memcpy(out + off, &pixel, sizeof(pixel));
        }
        out += row_bytes;
    }
    return TRUE;
}

static CARD32
first_paint_timeout(OsTimerPtr timer, CARD32 now, void *closure)
{
    (void)timer;
    (void)now;
    (void)closure;
    signal_change();
    return 0;
}

static void
defer_unpainted_layers(Layer **all, unsigned n)
{
    uint64_t now = now_us(), next = 0;
    for (unsigned i = 0; i < n; ++i) {
        Layer *L = all[i];
        L->held = live_layers_armed && !(flags & RESET) && !L->announced &&
                  L->paint_until > now && now;
        if (L->held && (!next || L->paint_until < next))
            next = L->paint_until;
    }
    if (!next) {
        TimerCancel(paint_timer);
        return;
    }
    /* Request another normal publication even when no client ever paints.
     * A single earliest deadline covers all windows and does not hold a
     * window pointer across destruction, reparenting or an X server reset. */
    paint_timer = TimerSet(paint_timer, 0, (next - now + 999) / 1000,
                           first_paint_timeout, NULL);
    if (!paint_timer)
        for (unsigned i = 0; i < n; ++i)
            all[i]->held = FALSE;
}

static Bool
build_layers_section(WindowPtr root, unsigned char *dst, size_t cap,
                     uint32_t *out_bytes, uint32_t *out_count)
{
    *out_bytes = 0;
    *out_count = 0;
    if (noCompositeExtension || layers_need_fallback || !root ||
        xb_external_compositor_active(root))
        return FALSE;
    ScreenPtr screen = root->drawable.pScreen;

    Layer *all_layers[MAX_COMPOSITE_LAYERS];
    Bool seen[MAX_COMPOSITE_LAYERS] = {0};
    unsigned all_count = 0;

    for (WindowPtr win = root->lastChild; win; win = win->prevSib) {
        if (!win->viewable || win->drawable.class == InputOnly ||
            win->redirectDraw == RedirectDrawNone)
            continue;
        PixmapPtr pix = screen->GetWindowPixmap(win);
        if (!layer_pixmap_ok(win, pix))
            return FALSE;
        Layer *L = find_layer_by_pix(pix);
        if (!L || L->opaque != layer_is_opaque(win, pix))
            L = enroll_layer(win, pix);
        if (!L)
            return FALSE;
        L->win = win;
        if (all_count >= MAX_COMPOSITE_LAYERS)
            return FALSE;
        unsigned idx = (unsigned)(L - layers);
        if (seen[idx])
            return FALSE;
        seen[idx] = TRUE;
        all_layers[all_count++] = L;
    }

    /* Drop previously tracked layers that are no longer visible top-level children. */
    for (unsigned i = 0; i < MAX_COMPOSITE_LAYERS; ++i) {
        if (layers[i].pix && !seen[i]) {
            WindowPtr lw = layers[i].win;
            AutoRedir *ar = find_auto_redir_by_win(lw);
            forget_layer(&layers[i], TRUE);
            if (ar && lw && !lw->viewable) {
                XID ccw_id = ar->ccw_id;
                XID wid = ar->wid;
                *ar = (AutoRedir){0};
                WindowPtr found = NULL;
                if (dixLookupWindow(&found, wid, serverClient,
                                    DixReadAccess) == Success && found == lw)
                    xb_comp_auto_unredirect(found, ccw_id);
            }
        }
    }
    if (layers_need_fallback)
        return FALSE;

    RegionRec screen_rgn;
    RegionRec vis[MAX_COMPOSITE_LAYERS];
    unsigned vis_init = 0;
    Layer *scene[MAX_COMPOSITE_LAYERS];
    uint8_t opacities[MAX_COMPOSITE_LAYERS];
    unsigned scene_count = 0;
    uint32_t total_clips = 0;
    BoxRec screen_box = { 0, 0, (int)w, (int)h };
    RegionInit(&screen_rgn, &screen_box, 1);
    Bool ok = FALSE;

    defer_unpainted_layers(all_layers, all_count);
    /* Compute effective shaped & sibling-occluded visible regions directly from
       `win->borderSize` (CompWindowPtr->borderClip is empty for manual redirects).
       Omit layers whose effective visible region is empty while keeping them enrolled. */
    for (unsigned i = 0; i < all_count; ++i) {
        Layer *L = all_layers[i];
        if (L->held)
            continue;
        int lx = L->pix->screen_x;
        int ly = L->pix->screen_y;
        if (lx < INT16_MIN || lx > INT16_MAX || ly < INT16_MIN || ly > INT16_MAX)
            goto done;
        RegionRec cur_vis;
        if (!compute_layer_vis(root, L->win, L->pix, &screen_rgn, &cur_vis, TRUE)) {
            RegionUninit(&cur_vis);
            goto done;
        }
        int nclip = RegionNumRects(&cur_vis);
        if (nclip < 0 || (unsigned)nclip > MAX_LAYER_CLIPS ||
            total_clips + (unsigned)nclip > MAX_TOTAL_LAYER_CLIPS) {
            RegionUninit(&cur_vis);
            goto done;
        }
        if (nclip == 0) {
            RegionUninit(&cur_vis);
            continue;
        }
        vis[vis_init] = cur_vis;
        vis_init++;
        scene[scene_count] = L;
        opacities[scene_count] = layer_opacity(L->win);
        ++scene_count;
        total_clips += (unsigned)nclip;
    }

    /* Verify any XB_ALPHA_GLYPH targeting a layer still matches a visible scene layer. */
    Bool has_layer_glyph = FALSE;
    for (unsigned i = 0; i < count; ++i) {
        if (ops[i].kind == XB_ALPHA_GLYPH && ops[i].dst != 0) {
            Bool found = FALSE;
            has_layer_glyph = TRUE;
            for (unsigned j = 0; j < scene_count; ++j) {
                if (scene[j]->id == ops[i].dst && scene[j]->gen == ops[i].dgen) {
                    found = TRUE;
                    break;
                }
            }
            if (!found)
                goto done;
        }
    }

    uint32_t drop_count = pending_layer_drop_count;
    uint32_t def_count = 0, patch_count = 0;
    /* A hidden window may first become visible after newer layers or
     * pixmaps have already been published. Allocate its generation on
     * first publication so creates stay globally increasing across frames. */
    Layer *defs[MAX_COMPOSITE_LAYERS];
    for (unsigned i = 0; i < scene_count; ++i) {
        if (!scene[i]->announced) {
            if (generation == UINT32_MAX)
                goto done;
            scene[i]->gen = ++generation;
            defs[def_count++] = scene[i];
        }
    }

    Bool scene_same = prev_scene_valid ? (scene_count == prev_scene_count) : (scene_count == 0);
    Bool has_patches = FALSE;
    for (unsigned i = 0; i < scene_count; ++i) {
        Layer *L = scene[i];
        int lx = L->pix->screen_x;
        int ly = L->pix->screen_y;
        unsigned lw = L->pix->drawable.width;
        unsigned lh = L->pix->drawable.height;
        int nclip = RegionNumRects(&vis[i]);
        if (scene_same) {
            const PrevLayerScene *prev = &prev_scene[i];
            if (prev->id != L->id || prev->gen != L->gen ||
                prev->lx != lx || prev->ly != ly ||
                prev->lw != lw || prev->lh != lh ||
                prev->opacity != opacities[i] || prev->opaque != L->opaque ||
                prev->clip_count != (uint32_t)nclip) {
                scene_same = FALSE;
            } else if (nclip > 0) {
                BoxPtr cb = RegionRects(&vis[i]);
                if (memcmp(cb, &prev_scene_clips[prev->clip_offset],
                           (size_t)nclip * sizeof(BoxRec)) != 0)
                    scene_same = FALSE;
            }
        }
        BoxRec bounds = { 0, 0, (int)lw, (int)lh };
        RegionRec lclip;
        RegionInit(&lclip, &bounds, 1);
        RegionIntersect(&L->invalid, &L->invalid, &lclip);
        RegionUninit(&lclip);
        if (RegionBroken(&L->invalid))
            goto done;
        if (RegionNotEmpty(&L->invalid))
            has_patches = TRUE;
    }

    /* Omit unchanged XBL1 sections (including empty initial/steady scenes)
       so idle ticks stay Idle and XBG1 Underlay remains active without layers. */
    if (!drop_count && !def_count && !has_layer_glyph && !has_patches && scene_same) {
        for (unsigned i = 0; i < all_count; ++i) {
            if (all_layers[i]->damage)
                DamageEmpty(all_layers[i]->damage);
        }
        prev_scene_valid = TRUE;
        prev_scene_count = scene_count;
        *out_bytes = 0;
        *out_count = 0;
        ok = TRUE;
        goto done;
    }

    if (cap < 16U + (size_t)drop_count * 8U + (size_t)def_count * 20U)
        goto done;

    unsigned char *p = dst + 16U;
    unsigned char *end = dst + cap;
    for (uint32_t i = 0; i < drop_count; ++i) {
        put_u32_le(p, pending_layer_drops[i].id);
        put_u32_le(p + 4U, pending_layer_drops[i].gen);
        p += 8U;
    }
    for (uint32_t i = 0; i < def_count; ++i) {
        Layer *L = defs[i];
        put_u32_le(p, L->id);
        put_u32_le(p + 4U, L->gen);
        put_u32_le(p + 8U, L->pix->drawable.width);
        put_u32_le(p + 12U, L->pix->drawable.height);
        put_u32_le(p + 16U, L->opaque ? 1U : 0U);
        p += 20U;
    }

    for (unsigned i = 0; i < scene_count; ++i) {
        Layer *L = scene[i];
        int lx = L->pix->screen_x;
        int ly = L->pix->screen_y;
        unsigned lw = L->pix->drawable.width;
        unsigned lh = L->pix->drawable.height;
        int nclip = RegionNumRects(&vis[i]);
        if ((size_t)(end - p) < 36U + (size_t)nclip * 16U)
            goto done;
        put_u32_le(p, L->id);
        put_u32_le(p + 4U, L->gen);
        put_u32_le(p + 8U, (uint32_t)lx);
        put_u32_le(p + 12U, (uint32_t)ly);
        put_u32_le(p + 16U, lw);
        put_u32_le(p + 20U, lh);
        put_u32_le(p + 24U, opacities[i]);
        put_u32_le(p + 28U, L->opaque ? 1U : 0U);
        put_u32_le(p + 32U, (uint32_t)nclip);
        p += 36U;
        BoxPtr cb = RegionRects(&vis[i]);
        for (int j = 0; j < nclip; ++j, ++cb) {
            put_u32_le(p, (uint32_t)cb->x1);
            put_u32_le(p + 4U, (uint32_t)cb->y1);
            put_u32_le(p + 8U, (uint32_t)(cb->x2 - cb->x1));
            put_u32_le(p + 12U, (uint32_t)(cb->y2 - cb->y1));
            p += 16U;
        }
    }

    for (unsigned i = 0; i < scene_count; ++i) {
        Layer *L = scene[i];
        int lw = (int)L->pix->drawable.width;
        int lh = (int)L->pix->drawable.height;
        int nrect = RegionNumRects(&L->invalid);
        BoxPtr b = RegionRects(&L->invalid);
        for (int j = 0; j < nrect; ++j, ++b) {
            int pw = b->x2 - b->x1;
            int ph = b->y2 - b->y1;
            if (pw <= 0 || ph <= 0 || b->x1 < 0 || b->y1 < 0 ||
                b->x2 > lw || b->y2 > lh)
                goto done;
            size_t pix_bytes = (size_t)pw * (size_t)ph * 4U;
            if (patch_count >= MAX_OPS ||
                (size_t)(end - p) < 24U + pix_bytes)
                goto done;
            put_u32_le(p, L->id);
            put_u32_le(p + 4U, L->gen);
            put_u32_le(p + 8U, (uint32_t)b->x1);
            put_u32_le(p + 12U, (uint32_t)b->y1);
            put_u32_le(p + 16U, (uint32_t)pw);
            put_u32_le(p + 20U, (uint32_t)ph);
            unsigned char *img = p + 24U;
            if (!read_opaque_layer(L, b, img)) {
                unsigned long pm = L->opaque ? RGB : 0xffffffffUL;
                screen->GetImage(&L->pix->drawable, b->x1, b->y1, pw, ph,
                                 ZPixmap, pm, (char *)img);
                if (L->opaque) {
                    for (size_t off = 3; off < pix_bytes; off += 4)
                        img[off] = 0xff;
                }
            }
            p += 24U + pix_bytes;
            ++patch_count;
        }
    }

    size_t total = (size_t)(p - dst);
    /* Each alpha run is already represented by an entry in count. Allow
     * one additional definition per distinct glyph and one SetScene. */
    if (count + mask_count + alpha_defs + drop_count + def_count +
        patch_count + 1U > MAX_OPS ||
        total > MAX_LAYER_SECTION_BYTES || total > UINT32_MAX)
        goto done;
    put_u32_le(dst, drop_count);
    put_u32_le(dst + 4U, def_count);
    put_u32_le(dst + 8U, patch_count);
    put_u32_le(dst + 12U, scene_count);
    uint32_t clip_cursor = 0;
    for (unsigned i = 0; i < scene_count; ++i) {
        Layer *L = scene[i];
        uint32_t nclip = (uint32_t)RegionNumRects(&vis[i]);
        prev_scene[i] = (PrevLayerScene){
            .id = L->id,
            .gen = L->gen,
            .lx = L->pix->screen_x,
            .ly = L->pix->screen_y,
            .lw = L->pix->drawable.width,
            .lh = L->pix->drawable.height,
            .opacity = opacities[i],
            .opaque = L->opaque,
            .clip_offset = clip_cursor,
            .clip_count = nclip,
        };
        if (nclip > 0) {
            memcpy(&prev_scene_clips[clip_cursor], RegionRects(&vis[i]),
                   (size_t)nclip * sizeof(BoxRec));
            clip_cursor += nclip;
        }
        L->announced = TRUE;
        L->paint_until = 0;
        RegionEmpty(&L->invalid);
        if (L->damage)
            DamageEmpty(L->damage);
    }
    prev_scene_count = scene_count;
    prev_scene_valid = TRUE;
    pending_layer_drop_count = 0;
    *out_bytes = (uint32_t)total;
    *out_count = scene_count;
    ok = TRUE;

done:
    for (unsigned i = 0; i < vis_init; ++i)
        RegionUninit(&vis[i]);
    RegionUninit(&screen_rgn);
    return ok;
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
        (RegionBroken(residual) || count + mask_count + alpha_defs + RegionNumRects(residual) > limit ||
         !within_budget(residual)))
        force_reset(OVERFLOW);
    if (flags & RESET) {
        count = 0;
        BoxRec full = { 0, 0, w, h };
        RegionReset(residual, &full);
        RegionReset(&dirty, &full);
    }
    if (flags & (RESET | PIXELS))
        reset_publish_objects();
    /* Decide whether external compositor owns compositing vs standalone RedirectDrawManual. */
    uint32_t layers_bytes = 0, layers_count = 0, layer_flags = 0;
    Bool ext_comp = with_layers && !noCompositeExtension &&
        xb_external_compositor_active(root);
    Bool try_layers = with_layers && !noCompositeExtension && !(flags & PIXELS) && !ext_comp;
    if (ext_comp) {
        if (!layers_in_fallback || fallback_wins_valid) {
            forget_fallback_wins();
            restart_layers(residual, TRUE);
        }
        try_layers = FALSE;
        layer_flags = XB_LAYERS_FALLBACK;
    } else if (with_layers && !noCompositeExtension && layers_in_fallback) {
        if (try_layers && layers_can_resume(root)) {
            /* The previous root includes the software-composited pixels.
             * Replace it before drawing the new layers, even on an idle root. */
            forget_fallback_wins();
            restart_layers(residual, FALSE);
        } else {
            if (!fallback_wins_valid && !(flags & RESET))
                restart_layers(residual, TRUE);
            try_layers = FALSE;
            layer_flags = XB_LAYERS_FALLBACK;
        }
    }
    if (try_layers && layers_need_fallback) {
        restart_layers(residual, TRUE);
        try_layers = FALSE;
        layer_flags = XB_LAYERS_FALLBACK;
    }
    if (try_layers) {
        if (!prepare_auto_redirects(root)) {
            restart_layers(residual, TRUE);
            try_layers = FALSE;
            layer_flags = XB_LAYERS_FALLBACK;
        } else if (objects[0].damage) {
            RegionPtr rd = DamageRegion(objects[0].damage);
            if (RegionNotEmpty(rd)) {
                BoxRec bounds = { 0, 0, (int)w, (int)h };
                RegionRec clipped;
                RegionInit(&clipped, &bounds, 1);
                RegionIntersect(&clipped, &clipped, rd);
                if (RegionNotEmpty(&clipped)) {
                    RegionUnion(&dirty, &dirty, &clipped);
                    RegionUnion(residual, residual, &clipped);
                    check_region(&dirty);
                    check_region(residual);
                }
                RegionUninit(&clipped);
                DamageEmpty(objects[0].damage);
            }
        }
    }
    Bool soft_composite = with_layers && !noCompositeExtension && !ext_comp &&
        ((flags & PIXELS) || (layers_in_fallback && !try_layers));
    if (soft_composite && !(flags & RESET)) {
        /* Root ops read and write the uncomposited root on the X server.
         * A client holding a flattened root must receive final pixels instead. */
        if (count || mask_count || nlearns) {
            RegionUnion(residual, residual, &dirty);
            count = 0;
            reset_publish_objects();
        }
        sync_fallback_wins(root, residual, fallback_wins_valid);
        if (RegionBroken(residual) ||
            count + mask_count + alpha_defs + RegionNumRects(residual) > limit ||
            !within_budget(residual)) {
            BoxRec full = { 0, 0, w, h };
            force_reset(OVERFLOW);
            reset_publish_objects();
            count = 0;
            RegionReset(residual, &full);
            RegionReset(&dirty, &full);
        }
    }
    if (nlearns)
        prepare_learns(RegionNumRects(residual) + mask_count + alpha_defs);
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
        if (soft_composite)
            composite_manual_layers_into_box(root, b, slot->pixels + bytes);
        bytes += op->w * op->h * 4;
    }
    if (soft_composite && (flags & RESET))
        sync_fallback_wins(root, residual, FALSE);
    if (nlearns)
        commit_learns();
    snapshot_tree(root, bytes);
    if (with_masks && mask_rows) {
        slot->reserved[5] = mask_rows * sizeof(uint32_t);
        memcpy(slot->pixels + bytes + slot->reserved[1], mask_data, slot->reserved[5]);
    }
    size_t metrics_reserve = with_metrics ? sizeof(metrics) : 0;
    size_t ext_end = bytes + slot->reserved[1] + slot->reserved[5] + metrics_reserve;
    size_t alpha_bytes = 0;
    if (with_alpha_glyphs && alpha_runs) {
        size_t total_alpha = 8U + (size_t)alpha_defs_len + (size_t)alpha_runs_len;
        size_t slot_pixels_cap = slot_len - sizeof(Slot);
        if (total_alpha <= MAX_ALPHA_GLYPH_BYTES &&
            ext_end <= slot_pixels_cap && total_alpha <= slot_pixels_cap - ext_end) {
            unsigned char *ap = slot->pixels + ext_end;
            put_u32_le(ap, alpha_defs);
            put_u32_le(ap + 4U, alpha_runs);
            memcpy(ap + 8U, alpha_defs_buf, alpha_defs_len);
            memcpy(ap + 8U + alpha_defs_len, alpha_runs_buf, alpha_runs_len);
            slot->reserved[8] = TAG_XBA1;
            slot->reserved[9] = (uint32_t)total_alpha;
            slot->reserved[10] = alpha_defs;
            alpha_bytes = total_alpha;
            ext_end += alpha_bytes;
        } else {
            force_reset(OVERFLOW);
            __atomic_add_fetch(&slot->losses, 1, __ATOMIC_RELAXED);
            publishing = FALSE;
            return;
        }
    }
    if (try_layers) {
        size_t slot_pixels_cap = slot_len - sizeof(Slot);
        size_t layer_cap = ext_end <= slot_pixels_cap ? slot_pixels_cap - ext_end : 0;
        size_t wire = layer_wire_budget(bytes);
        if (layer_cap > wire)
            layer_cap = wire;
        if (build_layers_section(root, slot->pixels + ext_end, layer_cap,
                                 &layers_bytes, &layers_count)) {
            if (layers_bytes > 0) {
                slot->reserved[11] = TAG_XBL1;
                slot->reserved[12] = layers_bytes;
                slot->reserved[13] = layers_count;
                slot->reserved[14] = XB_LAYERS_ACTIVE;
            } else {
                slot->reserved[11] = 0;
                slot->reserved[12] = 0;
                slot->reserved[13] = 0;
                slot->reserved[14] = 0;
            }
        } else {
            restart_layers(residual, TRUE);
            BoxRec full = { 0, 0, w, h };
            bytes = 0;
            Op *op = record(XB_PATCH, objects, &full);
            screen->GetImage(&root->drawable, op->x, op->y, op->w, op->h,
                             ZPixmap, RGB, (char *)slot->pixels);
            if (!ext_comp) {
                composite_manual_layers_into_box(root, &full, slot->pixels);
                sync_fallback_wins(root, residual, FALSE);
            }
            bytes = (size_t)op->w * op->h * 4;
            snapshot_tree(root, bytes);
            set_layer_fallback_headers(XB_LAYERS_FALLBACK);
        }
    } else if (with_layers && !noCompositeExtension) {
        if (layer_flags == XB_LAYERS_FALLBACK)
            set_layer_fallback_headers(layer_flags);
        else
            slot->reserved[14] = layer_flags;
    }
    if (with_metrics) {
        slot->reserved[6] = 0x31444258; /* XBD1 */
        slot->reserved[7] = sizeof(metrics);
        metrics[READBACK_END_US] = now_us();
        memcpy(slot->pixels + bytes + slot->reserved[1] + slot->reserved[5],
               metrics, sizeof(metrics));
        memset(metrics, 0, sizeof(metrics));
    }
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
    mask_count = mask_rows = 0;
    clear_alpha_state();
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
        live_layers_armed = paint_gate && (request[1] & ARM_WAKE) && !(request[1] & PIXELS);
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
    TimerFree(paint_timer);
    paint_timer = NULL;
    live_layers_armed = FALSE;
    for (unsigned i = 0; i < MAX_OBJECTS; ++i)
        forget(&objects[i]);
    memset(auto_redirs, 0, sizeof(auto_redirs));
    forget_all_layers(FALSE);
    forget_fallback_wins();
    prev_scene_count = 0;
    prev_scene_valid = FALSE;
    layers_in_fallback = FALSE;
    layers_need_fallback = FALSE;
    cur_opcode = 0;
    suppress_root_depth = 0;
    suppress_root_saved = FALSE;
    suppress_move_depth = 0;
    suppress_move_layer = NULL;
    suppress_move_saved = FALSE;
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
    clear_alpha_state();
    memset(&text_batch, 0, sizeof(text_batch));
    span_request = filled_screen = FALSE;
    memset(&line_batch, 0, sizeof(line_batch));
    screen_dpi_x = screen_dpi_y = 0;
    last_mm_w = last_mm_h = 0;
    memset(metrics, 0, sizeof(metrics));
    damage_opcode = damage_minor = 0;
    next_serial = 0;
}

static Bool
xb_env_enabled(const char *name, Bool default_on)
{
    const char *v = getenv(name);
    if (!v || v[0] == '\0')
        return default_on;
    if (strcmp(v, "0") == 0 || strcmp(v, "false") == 0 ||
        strcmp(v, "FALSE") == 0 || strcmp(v, "False") == 0 ||
        strcmp(v, "off") == 0 || strcmp(v, "OFF") == 0 ||
        strcmp(v, "no") == 0 || strcmp(v, "NO") == 0)
        return FALSE;
    if (strcmp(v, "1") == 0 || strcmp(v, "true") == 0 ||
        strcmp(v, "TRUE") == 0 || strcmp(v, "True") == 0 ||
        strcmp(v, "on") == 0 || strcmp(v, "ON") == 0 ||
        strcmp(v, "yes") == 0 || strcmp(v, "YES") == 0)
        return TRUE;
    return default_on;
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
    with_alpha_glyphs = capture && getenv("XB_ALPHA_GLYPHS") != NULL;
    with_layers = capture && getenv("XB_LAYERS") != NULL;
    paint_gate = live && with_layers && xb_env_enabled("XB_FIRST_PAINT", TRUE);
    movable_layers = live && with_layers && xb_env_enabled("XB_INTERACTIVE_MOVE", FALSE);
    fast_layer_read = with_layers && xb_env_enabled("XB_FAST_LAYER_READ", TRUE);
    if ((with_layers || with_tree) && generation == 1)
        generation = 2;
    root_only = !visible_pixmaps && (with_tree || raster_ops || with_masks ||
                                    with_alpha_glyphs || with_layers ||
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
