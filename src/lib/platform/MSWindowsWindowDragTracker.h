/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include "deskflow/DragWindowInfo.h"

#include <cstdint>
#include <mutex>

#define WIN32_LEAN_AND_MEAN
#include <Windows.h>

//! Tracks native top-level window move drags on Windows via SetWinEventHook
class MSWindowsWindowDragTracker
{
public:
  MSWindowsWindowDragTracker() = default;
  ~MSWindowsWindowDragTracker();

  MSWindowsWindowDragTracker(const MSWindowsWindowDragTracker &) = delete;
  MSWindowsWindowDragTracker &operator=(const MSWindowsWindowDragTracker &) = delete;

  //! Start listening to EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND on the current message-loop thread
  void start();

  //! Stop listening and clear tracked state
  void stop();

  //! Populate \p info if a top-level window move drag is currently active
  bool getActiveDragWindow(deskflow::DragWindowInfo &info) const;

  //! Cancel the active modal move loop for \p hwndValue without triggering hook feedback loops
  bool cancelLocalDrag(uint64_t hwndValue);

private:
  static void CALLBACK winEventProc(
      HWINEVENTHOOK hook, DWORD event, HWND hwnd, LONG idObject, LONG idChild, DWORD eventThread, DWORD eventTime
  );

  void handleMoveSizeStart(HWND hwnd);
  void handleMoveSizeEnd(HWND hwnd);

  static bool isIgnoredSystemWindow(HWND hwnd);
  static bool isResizeHitTest(LRESULT hitTest);
  static std::string getWindowTitleUtf8(HWND hwnd);
  static uint32_t getWindowDpi(HWND hwnd);

  HWINEVENTHOOK m_hook = nullptr;

  mutable std::mutex m_mutex;
  bool m_active = false;
  HWND m_hwnd = nullptr;
  int32_t m_initialWidth = 0;
  int32_t m_initialHeight = 0;
  deskflow::DragWindowInfo m_info;

  static MSWindowsWindowDragTracker *s_instance;
};
