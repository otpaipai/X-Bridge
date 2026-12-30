/* Drive standalone manual redirects, one synchronous request per slot. */
#include <stdio.h>
#include <X11/Xlib.h>
#include <X11/extensions/Xrender.h>
#include <X11/extensions/shape.h>

/* The test host only needs the Xcomposite runtime library. */
extern void XCompositeRedirectWindow(Display *, Window, int);

static void
glyph(Display *d, Window root)
{
    XRenderPictFormat *a8 = XRenderFindStandardFormat(d, PictStandardA8);
    GlyphSet set = XRenderCreateGlyphSet(d, a8);
    Glyph id = 7;
    XGlyphInfo info = {16, 16, 0, 0, 16, 0};
    char mask[256];
    for (int i = 0; i < 256; i++)
        mask[i] = (char)i;
    XRenderAddGlyphs(d, set, &id, &info, 1, mask, sizeof(mask));
    XRenderColor color = {0xd210, 0x45ab, 0x1c8f, 0xffff};
    Picture fg = XRenderCreateSolidFill(d, &color);
    Picture dst = XRenderCreatePicture(d, root,
        XRenderFindVisualFormat(d, DefaultVisual(d, 0)), 0, NULL);
    XRenderCompositeString8(d, PictOpOver, fg, dst, a8, set, 0, 0, 8, 9, "\7\7\7\7", 4);
    XRenderFreePicture(d, dst);
    XRenderFreePicture(d, fg);
    XRenderFreeGlyphSet(d, set);
}

int
main(void)
{
    Display *d = XOpenDisplay(NULL);
    if (!d)
        return 1;
    Window root = DefaultRootWindow(d), wins[33];
    int n = 0;
    for (int cmd; (cmd = getchar()) != EOF;) {
        switch (cmd) {
        case 'w':
        case 'n': {
            int wide = cmd == 'w';
            if (n)
                return 2;
            for (; n < (wide ? 4 : 33); n++) {
                wins[n] = XCreateSimpleWindow(d, root, 10 + 34*n, 10,
                    wide ? 5120 : 124, wide ? 3168 : 144, 0, 0, 0xb51220 + n*2300);
                XCompositeRedirectWindow(d, wins[n], 1); /* CompositeRedirectManual */
                XMapWindow(d, wins[n]);
            }
            break;
        }
        case 'm': XMoveWindow(d, wins[0], 100, 280); break;
        case 'x': XDestroyWindow(d, wins[--n]); break;
        case 'g': glyph(d, root); break;
        case 's': {
            XRectangle stripes[65];
            for (int i = 0; i < 65; i++)
                stripes[i] = (XRectangle){0, 2*i, 110, 1};
            XShapeCombineRectangles(d, wins[0], ShapeBounding, 0, 0, stripes, 65,
                                    ShapeSet, Unsorted);
            break;
        }
        case 'u': XShapeCombineMask(d, wins[0], ShapeBounding, 0, 0, None, ShapeSet); break;
        case '.': break;
        case 'q': XCloseDisplay(d); return 0;
        default: return 3;
        }
        XSync(d, False);
        puts("ok");
        fflush(stdout);
    }
    return 0;
}
