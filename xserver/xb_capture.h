#ifndef XB_CAPTURE_H
#define XB_CAPTURE_H

#include "gc.h"
#include "window.h"
#include "region.h"
#include <X11/Xproto.h>

struct _Picture;
struct _PictFormat;
struct _GlyphList;
struct _Glyph;

void xb_init(void);
void xb_live_init(ScreenPtr screen);
void xb_create(PixmapPtr pixmap);
void xb_free(PixmapPtr pixmap, XID id);
void xb_fill(DrawablePtr dst, GCPtr gc, int x, int y, int w, int h,
             uint32_t and_bits, uint32_t xor_bits);
void xb_points(DrawablePtr d, GCPtr gc, int n, xPoint *points, RegionPtr clip,
               uint32_t and_bits, uint32_t xor_bits);
void xb_composite_auto(WindowPtr parent, RegionPtr region);
void xb_composite_auto_begin(WindowPtr win, WindowPtr parent, RegionPtr region);
void xb_composite_auto_end(void);
void xb_comp_move_notify_begin(WindowPtr win);
void xb_comp_move_notify_end(WindowPtr win);
void xb_before_realize(WindowPtr win);
Bool xb_skip_unmap_restore(WindowPtr win);
void xb_layer_alloc(WindowPtr win);
void xb_layer_realloc(WindowPtr win, PixmapPtr new_pixmap);
void xb_layer_drop(WindowPtr win);
void xb_auto_redir_forget_win(WindowPtr win);
Bool xb_comp_suppress_auto_update(WindowPtr win);
XID xb_comp_auto_redirect(WindowPtr win);
void xb_comp_auto_unredirect(WindowPtr win, XID ccw_id);
void xb_comp_flush_auto_layer(WindowPtr win);
void xb_overlay_auto_layers_for_getimage(DrawablePtr pDraw, int x, int y,
                                         int width, int height, int format,
                                         unsigned long planemask, char *buf,
                                         long stride);
Bool xb_shm_put_image_fast(DrawablePtr pDraw, GCPtr pGC, int depth,
                           unsigned int format, int total_w, int total_h,
                           int src_x, int src_y, int src_w, int src_h,
                           int dst_x, int dst_y, char *data);
RegionPtr xb_comp_redirect_clip(WindowPtr win);
Bool xb_comp_overlay_mapped(ScreenPtr screen);
Bool xb_external_compositor_active(WindowPtr root);
void xb_alpha_glyphs_begin(void);
void xb_alpha_glyphs(CARD8 op, struct _Picture *src, struct _Picture *dst,
                     struct _PictFormat *mask_format, INT16 x_src, INT16 y_src,
                     int nlist, struct _GlyphList *lists, struct _Glyph **glyphs);
void xb_lines(DrawablePtr d, GCPtr gc, int n, xPoint *points, xSegment *segments,
              RegionPtr clip, uint32_t and_bits, uint32_t xor_bits, unsigned bias);
Bool xb_segment_start(DrawablePtr d, GCPtr gc);
void xb_segment_run(int x, int y, int dx, int dy, int error, int count);
void xb_text_abort(void);
void xb_text_background(DrawablePtr d, GCPtr gc, RegionPtr clip, int x, int y,
                        int width, int height, uint32_t color);
void xb_glyph(DrawablePtr d, GCPtr gc, int x, int y, int width, int height,
              const unsigned char *bits, int stride, uint32_t color);
void xb_copy(DrawablePtr src, DrawablePtr dst, GCPtr gc, BoxPtr boxes,
             int n, int dx, int dy, int move);
void xb_request_begin(unsigned opcode);
void xb_request_done(void);
void xb_boundary(WindowPtr root, Atom property, CARD32 frame);
#endif
