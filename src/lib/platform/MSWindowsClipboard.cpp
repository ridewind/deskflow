/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-FileCopyrightText: (C) 2012 - 2016 Synergy App Ltd
 * SPDX-FileCopyrightText: (C) 2002 Chris Schoeneman
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "platform/MSWindowsClipboard.h"

#include "base/Log.h"
#include "platform/MSWindowsClipboardBitmapConverter.h"
#include "platform/MSWindowsClipboardFacade.h"
#include "platform/MSWindowsClipboardHTMLConverter.h"
#include "platform/MSWindowsClipboardUTF16Converter.h"
#include "deskflow/WindowSidecarClient.h"
#include "platform/MSWindowsVirtualFileClipboard.h"

#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QString>

#include <iterator>
#include <shellapi.h>

//
// MSWindowsClipboard
//

UINT MSWindowsClipboard::s_ownershipFormat = 0;

MSWindowsClipboard::MSWindowsClipboard(HWND window)
    : m_window(window),
      m_time(0),
      m_facade(new MSWindowsClipboardFacade()),
      m_deleteFacade(true)
{
  // add converters, most desired first
  m_converters.push_back(new MSWindowsClipboardUTF16Converter);
  m_converters.push_back(new MSWindowsClipboardBitmapConverter);
  m_converters.push_back(new MSWindowsClipboardHTMLConverter);
}

MSWindowsClipboard::~MSWindowsClipboard()
{
  clearConverters();

  // dependency injection causes confusion over ownership, so we need
  // logic to decide whether or not we delete the facade. there must
  // be a more elegant way of doing this.
  if (m_deleteFacade)
    delete m_facade;
}

void MSWindowsClipboard::setFacade(IMSWindowsClipboardFacade &facade)
{
  delete m_facade;
  m_facade = &facade;
  m_deleteFacade = false;
}

bool MSWindowsClipboard::emptyUnowned()
{
  LOG_DEBUG("empty clipboard");

  // empty the clipboard (and take ownership)
  if (!EmptyClipboard()) {
    // unable to cause this in integ tests, but this error has never
    // actually been reported by users.
    LOG_WARN("failed to grab clipboard");
    return false;
  }

  return true;
}

bool MSWindowsClipboard::empty()
{
  if (!emptyUnowned()) {
    return false;
  }

  // mark clipboard as being owned by deskflow
  HGLOBAL data = GlobalAlloc(GMEM_MOVEABLE | GMEM_DDESHARE, 1);
  if (nullptr == SetClipboardData(getOwnershipFormat(), data)) {
    LOG_WARN("failed to set clipboard data");
    GlobalFree(data);
    return false;
  }

  return true;
}

void MSWindowsClipboard::add(Format format, const std::string &data)
{
  // exit early if there is no data to prevent spurious "failed to convert clipboard data" errors
  if (data.empty()) {
    LOG_DEBUG("not adding 0 bytes to clipboard format: %d", format);
    return;
  }
  if (format == Format::FileList) {
    // Defer OleSetClipboard until after CloseClipboard() releases the Win32 clipboard lock
    m_pendingRemoteFileList = data;
    return;
  }
  bool isSucceeded = false;
  // convert data to win32 form
  for (ConverterList::const_iterator index = m_converters.begin(); index != m_converters.end(); ++index) {
    IMSWindowsClipboardConverter *converter = *index;

    // skip converters for other formats
    if (converter->getFormat() == format) {
      HANDLE win32Data = converter->fromIClipboard(data);
      if (win32Data != nullptr) {
        LOG_DEBUG("add %d bytes to clipboard format: %d", data.size(), format);
        m_facade->write(win32Data, converter->getWin32Format());
        isSucceeded = true;
        break;
      } else {
        LOG_DEBUG("failed to convert clipboard data to platform format");
      }
    }
  }

  if (!isSucceeded) {
    LOG_DEBUG("missed clipboard data convert for format: %d", format);
  }
}

bool MSWindowsClipboard::open(Time time) const
{
  LOG_DEBUG("open clipboard");

  // The clipboard is a global mutex on Windows. We aren't always going to
  // get the lock on the first try, so try a few times before giving up.
  // Based on Chromium's ScopedClipboard::Acquire() retry loop.
  static constexpr int kRetryDelaysMs[] = {5, 10, 15, 20, 25, 30, 30, 30, 30};
  static constexpr int kMaxRetries = static_cast<int>(std::size(kRetryDelaysMs)) + 1;

  for (int i = 0; i < kMaxRetries; ++i) {
    if (OpenClipboard(m_window)) {
      std::scoped_lock lock{m_mutex};
      m_time = time;
      return true;
    }

    if (i < kMaxRetries - 1) {
      LOG_DEBUG("failed to open clipboard (attempt %d/%d, error=%d), retrying", i + 1, kMaxRetries, GetLastError());
      Sleep(kRetryDelaysMs[i]);
    }
  }

  LOG_WARN("failed to open clipboard after %d attempts: %d", kMaxRetries, GetLastError());
  return false;
}

void MSWindowsClipboard::close() const
{
  LOG_DEBUG("close clipboard");
  CloseClipboard();
  if (!m_pendingRemoteFileList.empty()) {
    std::string manifest = std::move(m_pendingRemoteFileList);
    m_pendingRemoteFileList.clear();
    deskflow::MSWindowsVirtualFileClipboard::instance().setRemoteManifest(manifest);
  }
}

IClipboard::Time MSWindowsClipboard::getTime() const
{
  std::scoped_lock lock{m_mutex};
  return m_time;
}

bool MSWindowsClipboard::has(Format format) const
{
  if (format == Format::FileList) {
    const bool hasDrop = (IsClipboardFormatAvailable(CF_HDROP) != 0);
    const bool owned = isOwnedByDeskflow();
    if (!hasDrop && !owned && !IsClipboardFormatAvailable(CF_UNICODETEXT) && !IsClipboardFormatAvailable(CF_DIB)) {
      std::string fmts;
      UINT fmt = 0;
      int n = 0;
      while ((fmt = EnumClipboardFormats(fmt)) != 0 && n < 12) {
        char nameBuf[128] = {};
        if (GetClipboardFormatNameA(fmt, nameBuf, sizeof(nameBuf)) > 0) {
          fmts += nameBuf;
        } else {
          fmts += std::to_string(fmt);
        }
        fmts += ",";
        ++n;
      }
      if (!fmts.empty()) {
        LOG_INFO("windows clipboard has no CF_HDROP/text/dib; formats=%s", fmts.c_str());
      }
    }
    return hasDrop && !owned;
  }
  for (ConverterList::const_iterator index = m_converters.begin(); index != m_converters.end(); ++index) {
    IMSWindowsClipboardConverter *converter = *index;
    if (converter->getFormat() == format) {
      if (IsClipboardFormatAvailable(converter->getWin32Format())) {
        return true;
      }
    }
  }
  return false;
}

std::string MSWindowsClipboard::get(Format format) const
{
  if (format == Format::FileList) {
    HANDLE hDrop = GetClipboardData(CF_HDROP);
    if (!hDrop)
      return {};
    const UINT count = DragQueryFileW(static_cast<HDROP>(hDrop), 0xFFFFFFFFu, nullptr, 0);
    if (count == 0)
      return {};
    QJsonArray paths;
    for (UINT i = 0; i < count; ++i) {
      const UINT len = DragQueryFileW(static_cast<HDROP>(hDrop), i, nullptr, 0);
      if (len == 0)
        continue;
      std::wstring buf(len + 1, L'\0');
      DragQueryFileW(static_cast<HDROP>(hDrop), i, buf.data(), len + 1);
      paths.append(QString::fromWCharArray(buf.c_str(), static_cast<qsizetype>(len)));
    }
    if (paths.isEmpty())
      return {};

    QJsonObject req;
    req.insert("cmd", "clip_export_files");
    req.insert("paths", paths);
    const std::string reqLine = QJsonDocument(req).toJson(QJsonDocument::Compact).toStdString();
    std::string reply;
    if (!deskflow::WindowSidecarClient::sendCommandAndReadReply(24810, reqLine, reply, 3000)) {
      deskflow::WindowSidecarClient::ensureSidecarRunning(true, 24810);
      if (!deskflow::WindowSidecarClient::sendCommandAndReadReply(24810, reqLine, reply, 3000)) {
        LOG_WARN("failed to export Windows clipboard files via sidecar on 127.0.0.1:24810");
        return {};
      }
    }
    const QJsonDocument respDoc = QJsonDocument::fromJson(QByteArray::fromStdString(reply));
    if (!respDoc.isObject() || !respDoc.object().value("ok").toBool(false)) {
      LOG_WARN("windows sidecar clip_export_files failed: %s", reply.c_str());
      return {};
    }
    const QJsonObject manifestObj = respDoc.object().value("manifest").toObject();
    if (manifestObj.isEmpty())
      return {};
    std::string manifestJson = QJsonDocument(manifestObj).toJson(QJsonDocument::Compact).toStdString();
    LOG_INFO(
        "exported %lld Windows clipboard file(s) via sidecar (manifest %zu bytes)",
        static_cast<long long>(paths.size()), manifestJson.size()
    );
    return manifestJson;
  }

  // find the converter for the first clipboard format we can handle
  IMSWindowsClipboardConverter *converter = nullptr;
  for (ConverterList::const_iterator index = m_converters.begin(); index != m_converters.end(); ++index) {

    converter = *index;
    if (converter->getFormat() == format) {
      break;
    }
    converter = nullptr;
  }

  // if no converter then we don't recognize any formats
  if (converter == nullptr) {
    LOG_WARN("no converter for format %d", format);
    return std::string();
  }

  // get a handle to the clipboard data
  HANDLE win32Data = GetClipboardData(converter->getWin32Format());
  if (win32Data == nullptr) {
    // nb: can't cause this using integ tests; this is only caused when
    // the selected converter returns an invalid format -- which you
    // cannot cause using public functions.
    return std::string();
  }

  // convert
  return converter->toIClipboard(win32Data);
}

void MSWindowsClipboard::clearConverters()
{
  for (ConverterList::iterator index = m_converters.begin(); index != m_converters.end(); ++index) {
    delete *index;
  }
  m_converters.clear();
}

bool MSWindowsClipboard::isOwnedByDeskflow()
{
  // create ownership format if we haven't yet
  if (s_ownershipFormat == 0) {
    s_ownershipFormat = RegisterClipboardFormat(TEXT("Deskflow Ownership"));
  }
  return (IsClipboardFormatAvailable(getOwnershipFormat()) != 0);
}

UINT MSWindowsClipboard::getOwnershipFormat()
{
  // create ownership format if we haven't yet
  if (s_ownershipFormat == 0) {
    s_ownershipFormat = RegisterClipboardFormat(TEXT("Deskflow Ownership"));
  }

  // return the format
  return s_ownershipFormat;
}
