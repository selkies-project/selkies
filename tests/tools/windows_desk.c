/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * A desktop of Windows a client's picture and input can be measured on, and the
 * hands and eyes of whoever sits at the client. Each works on the session it is
 * started in.
 *
 *   shell               succeeds where the taskbar is there and answers
 *   show LOG [LAYOUT]   four fields of one color each over the whole screen, as
 *                       x11_fields.c has them, under the keyboard layout named,
 *                       such as 00000407 for German. LOG gets a line per event:
 *                       "size W H", "press B X Y", "release B X Y", "text T"
 *   look PICTURE        keeps the screen as a BMP, and prints where the fields
 *                       are in it, "FIELD LEFT TOP RIGHT BOTTOM" for each
 *   click X Y           moves the pointer there and clicks
 *   keys CHORD ...      presses each chord: virtual keys in hexadecimal with a
 *                       plus between them, "a5+51" for AltGr+Q
 *   front               prints the process and the title of the window in front
 *   layout LAYOUT       has the window in front change to this layout
 *   read PID            prints what stands in the console of a process
 *   type PID TEXT       types TEXT and Enter into it
 *   close PID           closes its window, as the button in the corner does
 *   listen LOG START    writes into LOG what programs tell a debugger in lines
 *                       that begin with START, each with the time (UTC) and the
 *                       process, until it is ended; services are heard too, for
 *                       which it takes an administrator
 *
 * windows.yaml builds it for scripts/ci/verify-windows-session.ps1:
 *   x86_64-w64-mingw32-gcc -O2 -municode windows_desk.c -lgdi32 -ladvapi32
 */
#ifndef UNICODE
#define UNICODE
#endif
#define _UNICODE
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <windowsx.h>
#include <sddl.h>
#include <share.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

static const COLORREF FIELDS[4] = {RGB(200, 40, 40), RGB(40, 160, 60), RGB(40, 60, 200), RGB(220, 200, 40)};
static const char *const NAMES[4] = {"red", "green", "blue", "yellow"};
static FILE *seen;

static int fail(const char *what)
{
    fprintf(stderr, "windows_desk: %s: error %lu\n", what, GetLastError());
    return 1;
}

static void put_text(FILE *to, const wchar_t *text, int length)
{
    char bytes[1024];
    while (length > 0) {
        int part = length > 256 ? 256 : length;
        if (part < length && IS_HIGH_SURROGATE(text[part - 1]))
            part--;
        int wrote = WideCharToMultiByte(CP_UTF8, 0, text, part, bytes, sizeof bytes, NULL, NULL);
        fwrite(bytes, 1, wrote, to);
        text += part;
        length -= part;
    }
}

static LRESULT CALLBACK hear(HWND window, UINT message, WPARAM w, LPARAM l)
{
    static wchar_t high;
    switch (message) {
    case WM_PAINT: {
        PAINTSTRUCT paint;
        RECT all;
        HDC dc = BeginPaint(window, &paint);
        GetClientRect(window, &all);
        for (int i = 0; i < 4; i++) {
            RECT field = {i % 2 ? all.right / 2 : 0, i / 2 ? all.bottom / 2 : 0, all.right, all.bottom};
            HBRUSH brush = CreateSolidBrush(FIELDS[i]);
            FillRect(dc, &field, brush);
            DeleteObject(brush);
        }
        EndPaint(window, &paint);
        return 0;
    }
    case WM_DISPLAYCHANGE:
        SetWindowPos(window, HWND_TOPMOST, 0, 0, LOWORD(l), HIWORD(l), SWP_NOACTIVATE);
        InvalidateRect(window, NULL, FALSE);
        fprintf(seen, "size %d %d\n", LOWORD(l), HIWORD(l));
        break;
    case WM_LBUTTONDOWN:
    case WM_LBUTTONUP:
    case WM_RBUTTONDOWN:
    case WM_RBUTTONUP: {
        POINT at = {GET_X_LPARAM(l), GET_Y_LPARAM(l)};
        ClientToScreen(window, &at);
        fprintf(seen, "%s %d %ld %ld\n",
                message == WM_LBUTTONDOWN || message == WM_RBUTTONDOWN ? "press" : "release",
                message == WM_LBUTTONDOWN || message == WM_LBUTTONUP ? 1 : 3, at.x, at.y);
        break;
    }
    case WM_CHAR: {
        wchar_t text[2] = {high, (wchar_t)w};
        if (IS_HIGH_SURROGATE(w)) {
            high = (wchar_t)w;
            break;
        }
        if (w >= ' ' && w != 0x7f) {
            fputs("text ", seen);
            put_text(seen, high ? text : text + 1, high ? 2 : 1);
            fputc('\n', seen);
        }
        high = 0;
        break;
    }
    case WM_DESTROY:
        PostQuitMessage(0);
        break;
    default:
        return DefWindowProc(window, message, w, l);
    }
    fflush(seen);
    return 0;
}

static int shell(void)
{
    HWND bar = FindWindow(L"Shell_TrayWnd", NULL);
    return !(bar && GetShellWindow() && SendMessageTimeout(bar, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 1000, NULL));
}

static int show(const wchar_t *log, const wchar_t *layout)
{
    seen = _wfsopen(log, L"ab", _SH_DENYNO);
    if (!seen)
        return fail("the log");
    if (layout && !LoadKeyboardLayout(layout, KLF_ACTIVATE | KLF_SETFORPROCESS))
        return fail("the layout");
    WNDCLASS class = {.lpfnWndProc = hear,
                      .hInstance = GetModuleHandle(NULL),
                      .hCursor = LoadCursor(NULL, IDC_ARROW),
                      .lpszClassName = L"SelkiesFields"};
    RegisterClass(&class);
    int width = GetSystemMetrics(SM_CXSCREEN), height = GetSystemMetrics(SM_CYSCREEN);
    HWND window = CreateWindowEx(WS_EX_TOPMOST, class.lpszClassName, L"Selkies fields", WS_POPUP | WS_VISIBLE, 0, 0,
                                 width, height, NULL, NULL, class.hInstance, NULL);
    if (!window)
        return fail("the window");
    SetForegroundWindow(window);
    fprintf(seen, "layout %08x\n", (unsigned)(ULONG_PTR)GetKeyboardLayout(0));
    fprintf(seen, "size %d %d\n", width, height);
    fflush(seen);
    MSG message;
    while (GetMessage(&message, NULL, 0, 0) > 0) {
        TranslateMessage(&message);
        DispatchMessage(&message);
    }
    return 0;
}

/* From where to where `count` holds at least half as much as at its fullest, so that a stray color
 * in the client's interface is no field. */
static int span(const int *count, int length, int *first, int *last)
{
    int most = 0;
    *first = -1;
    for (int i = 0; i < length; i++)
        if (count[i] > most)
            most = count[i];
    for (int i = 0; i < length; i++) {
        if (most > 16 && count[i] * 2 >= most) {
            if (*first < 0)
                *first = i;
            *last = i + 1;
        }
    }
    return *first >= 0;
}

static int look(const wchar_t *path)
{
    int width = GetSystemMetrics(SM_CXSCREEN), height = GetSystemMetrics(SM_CYSCREEN);
    BITMAPINFOHEADER header = {.biSize = sizeof header,
                               .biWidth = width,
                               .biHeight = height,
                               .biPlanes = 1,
                               .biBitCount = 32,
                               .biSizeImage = (DWORD)(width * height * 4)};
    BYTE *pixels = NULL;
    HDC screen = GetDC(NULL), memory = CreateCompatibleDC(screen);
    HBITMAP bitmap = CreateDIBSection(memory, (BITMAPINFO *)&header, DIB_RGB_COLORS, (void **)&pixels, NULL, 0);
    if (!bitmap)
        return fail("a bitmap");
    SelectObject(memory, bitmap);
    if (!BitBlt(memory, 0, 0, width, height, screen, 0, 0, SRCCOPY | CAPTUREBLT))
        return fail("the screen");
    GdiFlush();
    BITMAPFILEHEADER start = {.bfType = 0x4d42,
                              .bfSize = sizeof start + sizeof header + header.biSizeImage,
                              .bfOffBits = sizeof start + sizeof header};
    FILE *file = _wfopen(path, L"wb");
    if (!file || fwrite(&start, sizeof start, 1, file) != 1 || fwrite(&header, sizeof header, 1, file) != 1 ||
        fwrite(pixels, header.biSizeImage, 1, file) != 1 || fclose(file))
        return fail("the picture");
    for (int field = 0; field < 4; field++) {
        int *across = calloc(width, sizeof *across), *down = calloc(height, sizeof *down);
        int red = GetRValue(FIELDS[field]), green = GetGValue(FIELDS[field]), blue = GetBValue(FIELDS[field]);
        for (int y = 0; y < height; y++) {
            const BYTE *pixel = pixels + (size_t)(height - 1 - y) * width * 4;
            for (int x = 0; x < width; x++, pixel += 4) {
                if (abs(pixel[2] - red) < 50 && abs(pixel[1] - green) < 50 && abs(pixel[0] - blue) < 50) {
                    across[x]++;
                    down[y]++;
                }
            }
        }
        int left, top, right, bottom;
        if (span(across, width, &left, &right) && span(down, height, &top, &bottom))
            printf("%s %d %d %d %d\n", NAMES[field], left, top, right, bottom);
        free(across);
        free(down);
    }
    return 0;
}

static int send_one(INPUT input)
{
    int sent = SendInput(1, &input, sizeof input) == 1;
    Sleep(60);
    return sent;
}

static int click(int x, int y)
{
    int width = GetSystemMetrics(SM_CXSCREEN), height = GetSystemMetrics(SM_CYSCREEN);
    INPUT move = {.type = INPUT_MOUSE,
                  .mi = {.dx = (x * 65536 + 32768) / width,
                         .dy = (y * 65536 + 32768) / height,
                         .dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE}};
    INPUT down = {.type = INPUT_MOUSE, .mi = {.dwFlags = MOUSEEVENTF_LEFTDOWN}};
    INPUT up = {.type = INPUT_MOUSE, .mi = {.dwFlags = MOUSEEVENTF_LEFTUP}};
    if (!send_one(move))
        return fail("the pointer");
    Sleep(300);
    return send_one(down) && send_one(up) ? 0 : fail("the click");
}

static INPUT key(WORD code, DWORD flags)
{
    INPUT input = {.type = INPUT_KEYBOARD, .ki = {.wVk = code, .dwFlags = flags}};
    HKL layout = GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), NULL));
    input.ki.wScan = (WORD)MapVirtualKeyEx(code, MAPVK_VK_TO_VSC, layout);
    if (code == VK_RMENU || code == VK_RCONTROL)
        input.ki.dwFlags |= KEYEVENTF_EXTENDEDKEY;
    return input;
}

static int keys(int count, wchar_t **chords)
{
    for (int i = 0; i < count; i++) {
        WORD held[8];
        int many = 0;
        for (wchar_t *at = chords[i]; many < 8;) {
            wchar_t *end;
            held[many++] = (WORD)wcstoul(at, &end, 16);
            if (*end != L'+')
                break;
            at = end + 1;
        }
        for (int k = 0; k < many; k++)
            if (!send_one(key(held[k], 0)))
                return fail("a key");
        while (many--)
            send_one(key(held[many], KEYEVENTF_KEYUP));
    }
    return 0;
}

static int front(void)
{
    wchar_t title[128];
    HWND window = GetForegroundWindow();
    DWORD process = 0;
    GetWindowThreadProcessId(window, &process);
    printf("%lu ", process);
    put_text(stdout, title, GetWindowText(window, title, 128));
    printf("\n");
    return 0;
}

static int change_layout(const wchar_t *name)
{
    HKL layout = LoadKeyboardLayout(name, 0);
    HWND window = GetForegroundWindow();
    DWORD thread = GetWindowThreadProcessId(window, NULL);
    if (!layout)
        return fail("the layout");
    PostMessage(window, WM_INPUTLANGCHANGEREQUEST, 0, (LPARAM)layout);
    for (int i = 0; i < 50; i++, Sleep(100)) {
        if (GetKeyboardLayout(thread) == layout) {
            wchar_t title[128];
            printf("layout %08x is that of: ", (unsigned)(ULONG_PTR)layout);
            put_text(stdout, title, GetWindowText(window, title, 128));
            printf("\n");
            return 0;
        }
    }
    return fail("the window in front keeps its layout");
}

/* Goes over to the console of `process`; what this one prints goes on to where it went. */
static int enter(DWORD process)
{
    FreeConsole();
    return AttachConsole(process);
}

static int read_console(DWORD process)
{
    CONSOLE_SCREEN_BUFFER_INFO info;
    if (!enter(process))
        return fail("the console");
    HANDLE screen = CreateFile(L"CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                               OPEN_EXISTING, 0, NULL);
    if (!GetConsoleScreenBufferInfo(screen, &info))
        return fail("the console's screen");
    /* A row that is full goes on in the next one, so that a sentence is found where it is broken */
    wchar_t *row = calloc(info.dwSize.X, sizeof *row);
    for (COORD at = {0, 0}; at.Y <= info.dwCursorPosition.Y; at.Y++) {
        DWORD length = 0;
        ReadConsoleOutputCharacter(screen, row, info.dwSize.X, at, &length);
        int full = length > 0 && row[length - 1] != L' ';
        while (length > 0 && row[length - 1] == L' ')
            length--;
        put_text(stdout, row, (int)length);
        fputs(full ? "" : "\n", stdout);
    }
    free(row);
    return 0;
}

static int type(DWORD process, const wchar_t *text)
{
    if (!enter(process))
        return fail("the console");
    HANDLE input = CreateFile(L"CONIN$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                              OPEN_EXISTING, 0, NULL);
    for (size_t i = 0; i <= wcslen(text); i++) {
        wchar_t letter = text[i] ? text[i] : L'\r';
        INPUT_RECORD records[2] = {{.EventType = KEY_EVENT}, {.EventType = KEY_EVENT}};
        for (int k = 0; k < 2; k++) {
            KEY_EVENT_RECORD *event = &records[k].Event.KeyEvent;
            event->bKeyDown = k == 0;
            event->wRepeatCount = 1;
            event->wVirtualKeyCode = letter == L'\r' ? VK_RETURN : 0;
            event->uChar.UnicodeChar = letter;
        }
        DWORD wrote = 0;
        if (!WriteConsoleInput(input, records, 2, &wrote) || wrote != 2)
            return fail("the console's keys");
    }
    return 0;
}

static int close_console(DWORD process)
{
    if (!enter(process))
        return fail("the console");
    /* Of a console in a terminal, this is a window without a face, which the terminal's owns */
    HWND window = GetAncestor(GetConsoleWindow(), GA_ROOTOWNER);
    FreeConsole();
    return PostMessage(window, WM_CLOSE, 0, 0) ? 0 : fail("the console's window");
}

/* What OutputDebugString fills in for whoever made the memory and the two events */
struct told {
    DWORD process;
    char text[4096 - sizeof(DWORD)];
};

static int overhear(const wchar_t *path, const wchar_t *start)
{
    char wanted[64];
    SECURITY_ATTRIBUTES who = {.nLength = sizeof who};
    FILE *log = _wfsopen(path, L"ab", _SH_DENYNO);
    if (!log)
        return fail("the log");
    if (!WideCharToMultiByte(CP_ACP, 0, start, -1, wanted, sizeof wanted, NULL, NULL))
        return fail("the start of a line");
    /* The administrators, and the two accounts Windows' camera service has */
    if (!ConvertStringSecurityDescriptorToSecurityDescriptor(L"D:(A;;GA;;;BA)(A;;GA;;;SY)(A;;GA;;;LS)", SDDL_REVISION_1,
                                                             &who.lpSecurityDescriptor, NULL))
        return fail("the rights");
    HANDLE ready = CreateEvent(&who, FALSE, FALSE, L"Global\\DBWIN_BUFFER_READY");
    if (!ready || GetLastError() == ERROR_ALREADY_EXISTS)
        return fail("another program listens");
    HANDLE filled = CreateEvent(&who, FALSE, FALSE, L"Global\\DBWIN_DATA_READY");
    HANDLE memory = CreateFileMapping(INVALID_HANDLE_VALUE, &who, PAGE_READWRITE, 0, sizeof(struct told),
                                      L"Global\\DBWIN_BUFFER");
    const struct told *told = memory ? MapViewOfFile(memory, FILE_MAP_READ, 0, 0, sizeof *told) : NULL;
    if (!filled || !told)
        return fail("the memory");
    fprintf(log, "listening\n");
    fflush(log);
    while (SetEvent(ready) && WaitForSingleObject(filled, INFINITE) == WAIT_OBJECT_0) {
        SYSTEMTIME now;
        int length = (int)strnlen(told->text, sizeof told->text);
        if (strncmp(told->text, wanted, strlen(wanted)))
            continue;
        while (length > 0 && (told->text[length - 1] == '\n' || told->text[length - 1] == '\r'))
            length--;
        GetSystemTime(&now);
        fprintf(log, "%02d:%02d:%02d.%03d %lu %.*s\n", now.wHour, now.wMinute, now.wSecond, now.wMilliseconds,
                told->process, length, told->text);
        fflush(log);
    }
    return fail("the wait");
}

int wmain(int argc, wchar_t **argv)
{
    const wchar_t *what = argc > 1 ? argv[1] : L"";
    DWORD process = argc > 2 ? wcstoul(argv[2], NULL, 10) : 0;
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    if (!wcscmp(what, L"shell") && argc == 2)
        return shell();
    if (!wcscmp(what, L"show") && (argc == 3 || argc == 4))
        return show(argv[2], argv[3]);
    if (!wcscmp(what, L"look") && argc == 3)
        return look(argv[2]);
    if (!wcscmp(what, L"click") && argc == 4)
        return click(_wtoi(argv[2]), _wtoi(argv[3]));
    if (!wcscmp(what, L"keys") && argc > 2)
        return keys(argc - 2, argv + 2);
    if (!wcscmp(what, L"front") && argc == 2)
        return front();
    if (!wcscmp(what, L"layout") && argc == 3)
        return change_layout(argv[2]);
    if (!wcscmp(what, L"read") && argc == 3)
        return read_console(process);
    if (!wcscmp(what, L"type") && argc == 4)
        return type(process, argv[3]);
    if (!wcscmp(what, L"close") && argc == 3)
        return close_console(process);
    if (!wcscmp(what, L"listen") && argc == 4)
        return overhear(argv[2], argv[3]);
    fprintf(stderr, "windows_desk: the comment at the head of its source says how it is used\n");
    return 2;
}
