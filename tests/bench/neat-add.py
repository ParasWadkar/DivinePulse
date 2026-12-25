"""Gives Neat Download Manager one address, the way a person would.

Neat has no command line, so this presses its own New URL button, fills in the
box and presses Download. It also closes the windows the last download left
behind, or they pile up through a race.

    python neat-add.py <url>      add a download
    python neat-add.py --tidy     only close what is left over
"""

import ctypes
import sys
import time

user32 = ctypes.windll.user32
HWND = ctypes.c_void_p
for name in ("FindWindowW", "FindWindowExW", "GetDlgItem"):
    getattr(user32, name).restype = HWND

WM_COMMAND, WM_SETTEXT, WM_CLOSE, BM_CLICK = 0x111, 0x0C, 0x10, 0xF5
TB_COMMANDTOINDEX = 0x419
MAIN = "Neat Download Manager 1.4"


def text_of(window):
    text = ctypes.create_unicode_buffer(260)
    user32.GetWindowTextW(HWND(window), text, 260)
    return text.value


def windows_of(process):
    """Every visible top-level window belonging to `process`."""
    found = []

    @ctypes.WINFUNCTYPE(ctypes.c_bool, HWND, ctypes.c_void_p)
    def look(window, _):
        owner = ctypes.c_ulong()
        user32.GetWindowThreadProcessId(HWND(window), ctypes.byref(owner))
        if owner.value == process and user32.IsWindowVisible(HWND(window)):
            found.append(window)
        return True

    user32.EnumWindows(look, None)
    return found


main = user32.FindWindowW(MAIN, None)
if not main:
    sys.exit("Neat is not running")
process = ctypes.c_ulong()
user32.GetWindowThreadProcessId(HWND(main), ctypes.byref(process))
for window in windows_of(process.value):
    if window != main:
        user32.PostMessageW(HWND(window), WM_CLOSE, 0, 0)
if sys.argv[1] == "--tidy":
    sys.exit()

toolbar = user32.FindWindowExW(HWND(main), None, "ToolbarWindow32", None)
add = next(i for i in range(1000, 1100) if user32.SendMessageW(HWND(toolbar), TB_COMMANDTOINDEX, i, 0) == 0)
user32.PostMessageW(HWND(main), WM_COMMAND, add, 0)

asking = None
for _ in range(200):
    asking = user32.FindWindowW("New URL", None)
    if asking:
        break
    time.sleep(0.01)
if not asking:
    sys.exit("the New URL window never opened")
box = user32.FindWindowExW(HWND(asking), None, "Edit", None)
user32.SendMessageW(HWND(box), WM_SETTEXT, 0, ctypes.c_wchar_p(sys.argv[1]))
button = user32.FindWindowExW(HWND(asking), None, "Button", "Download")
user32.PostMessageW(HWND(button), BM_CLICK, 0, 0)
