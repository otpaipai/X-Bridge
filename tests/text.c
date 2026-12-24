/* Core X text, server-visible patterns, and a real grayscale XRender glyph
 * set built by FreeType. No system display is opened by this module. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <X11/Xlib.h>
#include <X11/extensions/Xrender.h>
#include <ft2build.h>
#include FT_FREETYPE_H

static void check(int condition, const char *why)
{
    if (!condition) {
        fprintf(stderr,"text scene: %s\n",why);
        exit(1);
    }
}

static void unicode_label(Display *d, Picture dst)
{
    FT_Library ft;
    FT_Face face;
    const char *path="/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc";
    check(!FT_Init_FreeType(&ft),"FreeType initialization");
    check(!FT_New_Face(ft,path,2,&face),"missing Noto Sans CJK SC (fonts-noto-cjk)");
    check(!FT_Set_Pixel_Sizes(face,0,27),"font size");
    XRenderPictFormat *fmt=XRenderFindStandardFormat(d,PictStandardA8);
    check(fmt!=NULL,"A8 glyph format");
    GlyphSet set=XRenderCreateGlyphSet(d,fmt);
    /* 布线图层 4, with two repeated glyphs and a Latin label. */
    const unsigned ids[]={0x5e03,0x7ebf,0x56fe,0x5c42,0x34,0x7ebf,0x5c42,'A','1'};
    for (size_t i=0;i<sizeof(ids)/sizeof(*ids);++i) {
        if (i==5 || i==6)
            continue;
        Glyph id=ids[i];
        check(FT_Get_Char_Index(face,id)!=0,"missing character");
        check(!FT_Load_Char(face,id,FT_LOAD_RENDER|FT_LOAD_NO_HINTING),"glyph rasterization");
        FT_GlyphSlot g=face->glyph;
        FT_Bitmap b=g->bitmap;
        check(b.pixel_mode==FT_PIXEL_MODE_GRAY && b.pitch>0 && b.width<=128 && b.rows<=128,
              "expected an antialiased glyph");
        XGlyphInfo info={b.width,b.rows,-g->bitmap_left,g->bitmap_top,(g->advance.x+32)/64,0};
        int stride=(b.width+3)&~3;
        char body[128*128]={0};
        for (unsigned y=0;y<b.rows;++y)
            memcpy(body+y*stride,b.buffer+y*b.pitch,b.width);
        XRenderAddGlyphs(d,set,&id,&info,1,body,stride*b.rows);
    }
    XRenderColor ink={0xd000,0xcd00,0x8900,0xf000};
    Picture source=XRenderCreateSolidFill(d,&ink);
    XRenderCompositeString32(d,PictOpOver,source,dst,fmt,set,0,0,210,812,
                             ids,sizeof(ids)/sizeof(*ids));
    XRenderFreePicture(d,source);
    XRenderFreeGlyphSet(d,set);
    FT_Done_Face(face);
    FT_Done_FreeType(ft);
}

void text_cases(Display *d, Window root, GC gc, void (*barrier)(const char *))
{
    XFontStruct *small=XLoadQueryFont(d,"6x13");
    XFontStruct *large=XLoadQueryFont(d,"10x20");
    check(small && large,"missing X11 bitmap fonts 6x13 or 10x20");
    XSetFont(d,gc,small->fid);
    XSetForeground(d,gc,0x79dfd2);
    const char *label="M1 / M2 + via 45.00  M1 / M2 + via 45.00";
    XDrawString(d,root,gc,52,65,label,strlen(label));
    barrier("core-repeated");
    XSetBackground(d,gc,0x422336);
    XDrawImageString(d,root,gc,52,80,label,strlen(label));
    barrier("image-background");
    XTextItem items[]={
        {(char *)"ABC",3,0,small->fid},
        {(char *)"ABC",3,4,large->fid},
        {(char *)"ABC",3,7,small->fid}
    };
    XDrawText(d,root,gc,70,110,items,3);
    barrier("switch-font");
    XChar2b wide[]={{0,'A'},{0,'B'},{0,'A'},{0,'B'},{0,'A'}};
    XDrawString16(d,root,gc,280,110,wide,5);
    XDrawImageString16(d,root,gc,350,110,wide,5);
    barrier("core-16bit");
    XRectangle clip={94,132,125,9};
    XSetClipRectangles(d,gc,0,0,&clip,1,Unsorted);
    XDrawString(d,root,gc,67,140,label,strlen(label));
    XSetClipMask(d,gc,None);
    barrier("clipped-text");
    XDrawImageString(d,root,gc,-5,174,label,strlen(label));
    barrier("negative-text");
    XSetFunction(d,gc,GXxor);
    XDrawString(d,root,gc,98,180,label,strlen(label));
    XSetFunction(d,gc,GXcopy);
    barrier("xor-text");
    Window app=XCreateSimpleWindow(d,root,660,40,500,230,0,0,0x0c3341);
    XMapRaised(d,app);
    XSetFont(d,gc,large->fid);
    XDrawString(d,app,gc,2,40,label,strlen(label));
    XSetForeground(d,gc,0xeebb17);
    XDrawString(d,app,gc,2,64,label,strlen(label));
    barrier("translated-recolored");
    XDestroyWindow(d,app);
    barrier("text-exposure");
    Pixmap tile=XCreatePixmap(d,root,7,5,24);
    XSetForeground(d,gc,0x193657);
    XFillRectangle(d,tile,gc,0,0,7,5);
    XSetForeground(d,gc,0x4e9dad);
    XFillRectangle(d,tile,gc,2,3,4,1);
    XSetTile(d,gc,tile);
    XSetFillStyle(d,gc,FillTiled);
    XSetTSOrigin(d,gc,-19,13);
    XFillRectangle(d,root,gc,210,318,353,171);
    barrier("tile-negative-origin");
    XSetTSOrigin(d,gc,11,-9);
    XFillRectangle(d,root,gc,228,340,341,169);
    barrier("tile-shifted");
    XSetFillStyle(d,gc,FillSolid);
    XSetForeground(d,gc,0xee3819);
    XFillRectangle(d,tile,gc,0,0,2,2);
    XSetFillStyle(d,gc,FillTiled);
    XFillRectangle(d,root,gc,275,362,192,112);
    barrier("mutated-three-colors");
    const char bits[]={(char)0x41,0x22,0x14,8,0x14,0x22,(char)0x41};
    Pixmap stipple=XCreateBitmapFromData(d,root,bits,7,7);
    XSetStipple(d,gc,stipple);
    XSetFillStyle(d,gc,FillOpaqueStippled);
    XSetTSOrigin(d,gc,-17,-51);
    XFillRectangle(d,root,gc,643,369,389,303);
    barrier("opaque-stipple");
    XSetFillStyle(d,gc,FillStippled);
    XSetForeground(d,gc,0x317a16);
    XFillRectangle(d,root,gc,0,374,177,301);
    barrier("transparent-stipple");
    XFillRectangle(d,root,gc,51,350,1221,287);
    barrier("stipple-over-art");
    XRenderPictFormat *format=XRenderFindVisualFormat(d,DefaultVisual(d,0));
    check(format!=NULL,"missing XRender format");
    Picture picture=XRenderCreatePicture(d,root,format,0,NULL);
    unicode_label(d,picture);
    barrier("render-cjk");
    XRenderColor tint={0x3600,0x5900,0x4900,0x7300};
    XRenderFillRectangle(d,PictOpOver,picture,&tint,226,786,471,102);
    barrier("transparent-popup");
    XRenderFreePicture(d,picture);
    XFreePixmap(d,tile);
    XFreePixmap(d,stipple);
    XFreeFont(d,large);
    XFreeFont(d,small);
}
