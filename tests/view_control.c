/* Private Wine window geometry fixture. Exact class and test session only. */
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

/* Route the Display > Predictive window move command in the isolated viewer.
 * Wine menu handles are process-local. The caller checks the saved preference. */
static int toggle_prediction(HWND target)
{
    DWORD_PTR result;
    return SendMessageTimeoutW(target,WM_COMMAND,368,0,SMTO_ABORTIFHUNG,2000,&result)!=0;
}

int main(void)
{
    const char *enabled=getenv("XBRIDGE_PAINT_TEST");
    if (!enabled || (strcmp(enabled,"1") && strcmp(enabled,"layout")))
        return 2;
    const int layout=!strcmp(enabled,"layout");
    SetProcessDPIAware();
    HWND target=FindWindowW(L"XBridge.Desktop",NULL);
    wchar_t title[256];
    if (!target || !GetWindowTextW(target,title,256) ||
        wcscmp(title,layout?L"Layout Lab  \x00b7  X-Bridge":L"Paint Cases  \x00b7  X-Bridge"))
        return 3;
    puts("ready");
    fflush(stdout);
    for (int c;(c=getchar())!=EOF;) {
        if (!IsWindow(target) || (layout && c!='p' && c!='q')) return 4;
        switch(c) {
        case 's':
        case 'b':
            if (!SetWindowPos(target,HWND_TOP,81,46,c=='s'?860:1453,c=='s'?603:968,
                              SWP_SHOWWINDOW)) return 5;
            break;
        case 'i':
            ShowWindow(target,SW_MINIMIZE);
            break;
        case 'o': {
            /* One spare pixel on the right and bottom, no left/top margin.
             * Paint only the test window's margins magenta, then expose them. */
            RECT outer,client;
            if (!GetWindowRect(target,&outer) || !GetClientRect(target,&client)) return 10;
            int w=outer.right-outer.left-client.right+1281;
            int h=outer.bottom-outer.top-client.bottom+801;
            if (!SetWindowPos(target,HWND_TOP,83,47,w,h,SWP_SHOWWINDOW)) return 11;
            Sleep(150);
            if (!GetClientRect(target,&client) || client.right!=1281 || client.bottom!=801) return 12;
            RECT areas[2]={{0,800,1281,801},{1280,0,1281,801}};
            HDC dc=GetDC(target);
            HBRUSH brush=CreateSolidBrush(RGB(255,0,255));
            if (!dc || !brush) return 13;
            for (int i=0;i<2;++i)
                if (!FillRect(dc,&areas[i],brush)) return 14;
            GdiFlush();
            DeleteObject(brush);
            ReleaseDC(target,dc);
            for (int i=0;i<2;++i)
                if (!RedrawWindow(target,&areas[i],NULL,RDW_INVALIDATE|RDW_UPDATENOW)) return 15;
            break;
        }
        case 'r':
            ShowWindow(target,SW_RESTORE);
            SetForegroundWindow(target);
            break;
        case 'e':
        case 't':
            SendMessageW(target,WM_HSCROLL,c=='e'?SB_BOTTOM:SB_TOP,0);
            SendMessageW(target,WM_VSCROLL,c=='e'?SB_BOTTOM:SB_TOP,0);
            break;
        case 'a': {
            RECT r={111,83,333,401};
            if (!RedrawWindow(target,&r,NULL,RDW_INVALIDATE|RDW_UPDATENOW)) return 6;
            break;
        }
        case 'T':
            if (!toggle_prediction(target)) return 18;
            break;
        case 'D':
        case 'd': {
            // Trigger unrelated WM_PAINTs while the caller drags in Fit mode.
            // Limit exposure to this test window and a corner away from the drag.
            RECT r={4,4,8,8};
            ULONGLONG end=GetTickCount64()+1100;
            int toggled=0;
            while (GetTickCount64()<end) {
                if (c=='D' && !toggled && GetTickCount64()+980>=end) {
                    if (!toggle_prediction(target)) return 19;
                    toggled=1;
                }
                if (!RedrawWindow(target,&r,NULL,RDW_INVALIDATE|RDW_UPDATENOW)) return 16;
                Sleep(2);
            }
            break;
        }
        case 'f':
            if (!RedrawWindow(target,NULL,NULL,RDW_INVALIDATE|RDW_UPDATENOW)) return 7;
            break;
        case 'p':
            break;
        case 'x':
            return PostMessageW(target,WM_CLOSE,0,0) ? 0 : 17;
        case 'q':
            return 0;
        default:
            return 8;
        }
        Sleep(45);
        RECT r;
        POINT pt={0,0};
        if (!GetClientRect(target,&r) || !ClientToScreen(target,&pt)) return 9;
        printf("%ld %ld %ld %ld %d %d %d\n",pt.x,pt.y,r.right,r.bottom,
               GetScrollPos(target,SB_HORZ),GetScrollPos(target,SB_VERT),!!IsIconic(target));
        fflush(stdout);
    }
    return 0;
}
