/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include <atomic>
#include <mutex>
#include <string>
#include <thread>

#define WIN32_LEAN_AND_MEAN
#include <Windows.h>

namespace deskflow {

/**
 * RDP-style lazy-streaming virtual file clipboard for Windows.
 *
 * Runs a dedicated OLE STA thread so OleSetClipboard(IDataObject*) can expose
 * CFSTR_FILEDESCRIPTORW + CFSTR_FILECONTENTS (IStream) backed by the local
 * Rust sidecar read proxy (127.0.0.1:24812). Zero temp files are written and
 * Windows Explorer displays its native copy progress bar during Ctrl+V.
 */
class MSWindowsVirtualFileClipboard
{
public:
  static MSWindowsVirtualFileClipboard &instance();

  /// Replace the Windows clipboard with virtual files described by \p manifestJson.
  void setRemoteManifest(const std::string &manifestJson);

  /// Fallback for Windows 11 clipboards that only expose OLE DataObject:
  /// queries OleGetClipboard() on the STA thread for CF_HDROP / CFSTR_SHELLIDLIST
  /// and exports the paths via Windows sidecar (127.0.0.1:24810).
  std::string exportOleClipboardFiles();

private:
  MSWindowsVirtualFileClipboard() = default;
  ~MSWindowsVirtualFileClipboard();

  MSWindowsVirtualFileClipboard(const MSWindowsVirtualFileClipboard &) = delete;
  MSWindowsVirtualFileClipboard &operator=(const MSWindowsVirtualFileClipboard &) = delete;

  void ensureThreadStarted();
  void staThreadMain();
  void applyPendingManifestOnSta();
  std::string exportOleFilesOnSta();

  static LRESULT CALLBACK wndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam);

  std::mutex m_mutex;
  std::string m_pendingJson;
  std::thread m_staThread;
  std::atomic<bool> m_started{false};
  HWND m_hwnd = nullptr;
};

} // namespace deskflow
