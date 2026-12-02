/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "platform/MSWindowsWindowDragTracker.h"

#include "base/Log.h"
#include "platform/MSWindowsHook.h"

#include <cstring>
#include <string>
#include <vector>

MSWindowsWindowDragTracker *MSWindowsWindowDragTracker::s_instance = nullptr;

MSWindowsWindowDragTracker::~MSWindowsWindowDragTracker()
{
  stop();
}

void MSWindowsWindowDragTracker::start()
{
  if (m_hook != nullptr) {
    return;
  }

  s_instance = this;
  m_hook = SetWinEventHook(
      EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, nullptr, &MSWindowsWindowDragTracker::winEventProc, 0, 0,
      WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS
  );

  if (m_hook == nullptr) {
    LOG_WARN("failed to install window drag WinEventHook: error=%lu", GetLastError());
    s_instance = nullptr;
  } else {
    LOG_DEBUG("installed window drag WinEventHook");
  }
}

void MSWindowsWindowDragTracker::stop()
{
  if (m_hook != nullptr) {
    UnhookWinEvent(m_hook);
    m_hook = nullptr;
    LOG_DEBUG("uninstalled window drag WinEventHook");
  }

  if (s_instance == this) {
    s_instance = nullptr;
  }

  std::lock_guard<std::mutex> lock(m_mutex);
  m_active = false;
  m_hwnd = nullptr;
  m_initialWidth = 0;
  m_initialHeight = 0;
  m_info = {};
}

bool MSWindowsWindowDragTracker::getActiveDragWindow(deskflow::DragWindowInfo &info) const
{
  std::lock_guard<std::mutex> lock(m_mutex);
  if (!m_active || m_hwnd == nullptr || !IsWindow(m_hwnd) || !IsWindowVisible(m_hwnd)) {
    return false;
  }

  RECT rect{};
  if (!GetWindowRect(m_hwnd, &rect)) {
    return false;
  }

  const int32_t currentWidth = static_cast<int32_t>(rect.right - rect.left);
  const int32_t currentHeight = static_cast<int32_t>(rect.bottom - rect.top);

  // Guard against custom-chrome window resize drags where WM_NCHITTEST might not return a border code.
  if (m_initialWidth > 0 && m_initialHeight > 0 &&
      (currentWidth != m_initialWidth || currentHeight != m_initialHeight)) {
    return false;
  }

  info = m_info;
  info.x = static_cast<int32_t>(rect.left);
  info.y = static_cast<int32_t>(rect.top);
  info.width = currentWidth;
  info.height = currentHeight;
  info.dpi = getWindowDpi(m_hwnd);
  info.title = getWindowTitleUtf8(m_hwnd);
  return true;
}

bool MSWindowsWindowDragTracker::cancelLocalDrag(uint64_t hwndValue)
{
  HWND target = reinterpret_cast<HWND>(static_cast<uintptr_t>(hwndValue));
  {
    std::lock_guard<std::mutex> lock(m_mutex);
    if (target == nullptr) {
      target = m_hwnd;
    }
    m_active = false;
    m_hwnd = nullptr;
    m_initialWidth = 0;
    m_initialHeight = 0;
    m_info = {};
  }

  if (target == nullptr || !IsWindow(target)) {
    return false;
  }

  // Ask the window to exit its modal move/size loop cleanly.
  PostMessageW(target, WM_CANCELMODE, 0, 0);

  // If the target thread is still inside a modal move/size loop or left button is physically down,
  // inject a tagged LEFTUP event so MSWindowsHook ignores it (no feedback loop) while Windows exits move-size.
  const DWORD targetThreadId = GetWindowThreadProcessId(target, nullptr);
  GUITHREADINFO guiInfo{};
  guiInfo.cbSize = sizeof(guiInfo);
  const bool inMoveSize =
      (targetThreadId != 0 && GetGUIThreadInfo(targetThreadId, &guiInfo) && (guiInfo.flags & GUI_INMOVESIZE) != 0);
  const bool leftButtonDown = (GetAsyncKeyState(VK_LBUTTON) & 0x8000) != 0;

  if (inMoveSize || leftButtonDown) {
    // Press ESC first so Windows cancels any Aero Snap (half-screen snap) preview before releasing left mouse button.
    INPUT inputs[3]{};
    inputs[0].type = INPUT_KEYBOARD;
    inputs[0].ki.wVk = VK_ESCAPE;
    inputs[0].ki.wScan = static_cast<WORD>(MapVirtualKeyW(VK_ESCAPE, MAPVK_VK_TO_VSC));
    inputs[0].ki.dwExtraInfo = MSWindowsHook::kInjectedExtraInfoMagic;

    inputs[1] = inputs[0];
    inputs[1].ki.dwFlags = KEYEVENTF_KEYUP;

    inputs[2].type = INPUT_MOUSE;
    inputs[2].mi.dwFlags = MOUSEEVENTF_LEFTUP;
    inputs[2].mi.dwExtraInfo = MSWindowsHook::kInjectedExtraInfoMagic;

    SendInput(3, inputs, sizeof(INPUT));
  }

  LOG_DEBUG("canceled local window drag for hwnd=0x%llx", static_cast<unsigned long long>(hwndValue));
  return true;
}

void CALLBACK MSWindowsWindowDragTracker::winEventProc(
    HWINEVENTHOOK, DWORD event, HWND hwnd, LONG idObject, LONG idChild, DWORD, DWORD
)
{
  if (s_instance == nullptr || hwnd == nullptr || idObject != OBJID_WINDOW || idChild != CHILDID_SELF) {
    return;
  }

  if (event == EVENT_SYSTEM_MOVESIZESTART) {
    s_instance->handleMoveSizeStart(hwnd);
  } else if (event == EVENT_SYSTEM_MOVESIZEEND) {
    s_instance->handleMoveSizeEnd(hwnd);
  }
}

void MSWindowsWindowDragTracker::handleMoveSizeStart(HWND hwnd)
{
  HWND root = GetAncestor(hwnd, GA_ROOT);
  if (root != nullptr) {
    hwnd = root;
  }

  if (!IsWindow(hwnd) || !IsWindowVisible(hwnd) || isIgnoredSystemWindow(hwnd)) {
    return;
  }

  // Filter out border-resize drags via WM_NCHITTEST at the current cursor position.
  POINT pt{};
  if (GetCursorPos(&pt)) {
    DWORD_PTR hitTestResult = HTNOWHERE;
    const LPARAM lParam = MAKELPARAM(pt.x, pt.y);
    if (SendMessageTimeoutW(hwnd, WM_NCHITTEST, 0, lParam, SMTO_ABORTIFHUNG, 50, &hitTestResult) != 0) {
      if (isResizeHitTest(static_cast<LRESULT>(hitTestResult))) {
        LOG_DEBUG("ignoring resize drag on hwnd=0x%llx (hitTest=%lld)",
                  static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(hwnd)),
                  static_cast<long long>(hitTestResult));
        return;
      }
    }
  }

  RECT rect{};
  if (!GetWindowRect(hwnd, &rect)) {
    return;
  }

  deskflow::DragWindowInfo info;
  info.hwnd = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(hwnd));
  info.title = getWindowTitleUtf8(hwnd);
  info.x = static_cast<int32_t>(rect.left);
  info.y = static_cast<int32_t>(rect.top);
  info.width = static_cast<int32_t>(rect.right - rect.left);
  info.height = static_cast<int32_t>(rect.bottom - rect.top);
  info.dpi = getWindowDpi(hwnd);

  {
    std::lock_guard<std::mutex> lock(m_mutex);
    m_active = true;
    m_hwnd = hwnd;
    m_initialWidth = info.width;
    m_initialHeight = info.height;
    m_info = info;
  }

  LOG_DEBUG(
      "window drag started: hwnd=0x%llx title=\"%s\" rect=%d,%d %dx%d dpi=%u",
      static_cast<unsigned long long>(info.hwnd), info.title.c_str(), info.x, info.y, info.width, info.height,
      info.dpi
  );
}

void MSWindowsWindowDragTracker::handleMoveSizeEnd(HWND hwnd)
{
  HWND root = GetAncestor(hwnd, GA_ROOT);
  if (root != nullptr) {
    hwnd = root;
  }

  std::lock_guard<std::mutex> lock(m_mutex);
  if (m_active && (m_hwnd == hwnd || hwnd == nullptr)) {
    LOG_DEBUG("window drag ended: hwnd=0x%llx", static_cast<unsigned long long>(m_info.hwnd));
    m_active = false;
    m_hwnd = nullptr;
    m_initialWidth = 0;
    m_initialHeight = 0;
    m_info = {};
  }
}

bool MSWindowsWindowDragTracker::isIgnoredSystemWindow(HWND hwnd)
{
  const LONG_PTR style = GetWindowLongPtrW(hwnd, GWL_STYLE);
  if ((style & WS_CHILD) != 0) {
    return true;
  }

  wchar_t className[128] = {};
  if (GetClassNameW(hwnd, className, static_cast<int>(std::size(className))) == 0) {
    return false;
  }

  static const wchar_t *kIgnoredClasses[] = {
      L"Progman",
      L"WorkerW",
      L"Shell_TrayWnd",
      L"Shell_SecondaryTrayWnd",
      L"DV2ControlHost",
  };

  for (const wchar_t *ignored : kIgnoredClasses) {
    if (wcscmp(className, ignored) == 0) {
      return true;
    }
  }
  return false;
}

bool MSWindowsWindowDragTracker::isResizeHitTest(LRESULT hitTest)
{
  switch (hitTest) {
  case HTLEFT:
  case HTRIGHT:
  case HTTOP:
  case HTTOPLEFT:
  case HTTOPRIGHT:
  case HTBOTTOM:
  case HTBOTTOMLEFT:
  case HTBOTTOMRIGHT:
    return true;
  default:
    return false;
  }
}

std::string MSWindowsWindowDragTracker::getWindowTitleUtf8(HWND hwnd)
{
  const int length = GetWindowTextLengthW(hwnd);
  if (length <= 0) {
    return {};
  }

  std::wstring wide(static_cast<size_t>(length) + 1, L'\0');
  const int copied = GetWindowTextW(hwnd, wide.data(), length + 1);
  if (copied <= 0) {
    return {};
  }

  const int utf8Len = WideCharToMultiByte(CP_UTF8, 0, wide.c_str(), copied, nullptr, 0, nullptr, nullptr);
  if (utf8Len <= 0) {
    return {};
  }

  std::string utf8(static_cast<size_t>(utf8Len), '\0');
  WideCharToMultiByte(CP_UTF8, 0, wide.c_str(), copied, utf8.data(), utf8Len, nullptr, nullptr);
  return utf8;
}

uint32_t MSWindowsWindowDragTracker::getWindowDpi(HWND hwnd)
{
  using GetDpiForWindowFn = UINT(WINAPI *)(HWND);
  static const auto getDpiForWindow = reinterpret_cast<GetDpiForWindowFn>(
      GetProcAddress(GetModuleHandleW(L"user32.dll"), "GetDpiForWindow")
  );
  if (getDpiForWindow != nullptr) {
    const UINT dpi = getDpiForWindow(hwnd);
    if (dpi > 0) {
      return static_cast<uint32_t>(dpi);
    }
  }
  return 96;
}
