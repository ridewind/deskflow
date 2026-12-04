/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include <WinSock2.h>
#include <WS2tcpip.h>

#include "platform/MSWindowsVirtualFileClipboard.h"

#include "base/Log.h"
#include "deskflow/WindowSidecarClient.h"
#include "platform/MSWindowsClipboard.h"

#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QString>

#include <ole2.h>
#include <shellapi.h>
#include <shlobj.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <vector>

namespace deskflow {

namespace {

constexpr UINT kMsgApplyManifest = WM_APP + 101;
constexpr UINT kMsgExportOleFiles = WM_APP + 102;
constexpr uint16_t kLocalReadProxyPort = 24812;
constexpr uint32_t kMaxStreamReadChunk = 1024 * 1024; // 1 MiB

struct VirtualFileEntry
{
  uint32_t id = 0;
  std::wstring relWinPath;
  bool isDir = false;
  uint64_t size = 0;
  int64_t mtime = 0;
};

FILETIME unixSecondsToFileTime(int64_t unixSec)
{
  FILETIME ft{0, 0};
  if (unixSec <= 0)
    return ft;
  const uint64_t ticks = (static_cast<uint64_t>(unixSec) + 11644473600ULL) * 10000000ULL;
  ft.dwLowDateTime = static_cast<DWORD>(ticks & 0xFFFFFFFFULL);
  ft.dwHighDateTime = static_cast<DWORD>(ticks >> 32);
  return ft;
}

bool sendAll(SOCKET s, const char *buf, size_t len)
{
  size_t sent = 0;
  while (sent < len) {
    int n = ::send(s, buf + sent, static_cast<int>(len - sent), 0);
    if (n <= 0)
      return false;
    sent += static_cast<size_t>(n);
  }
  return true;
}

bool recvAll(SOCKET s, char *buf, size_t len)
{
  size_t got = 0;
  while (got < len) {
    int n = ::recv(s, buf + got, static_cast<int>(len - got), 0);
    if (n <= 0)
      return false;
    got += static_cast<size_t>(n);
  }
  return true;
}

class RemoteFileStream final : public IStream
{
public:
  RemoteFileStream(uint64_t clipId, uint32_t fileId, uint64_t fileSize, uint64_t initialPos = 0)
      : m_clipId(clipId),
        m_fileId(fileId),
        m_fileSize(fileSize),
        m_pos(initialPos)
  {
  }

  ~RemoteFileStream()
  {
    closeSocket();
  }

  // IUnknown
  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **ppvObject) override
  {
    if (!ppvObject)
      return E_POINTER;
    if (riid == IID_IUnknown || riid == IID_ISequentialStream || riid == IID_IStream) {
      *ppvObject = static_cast<IStream *>(this);
      AddRef();
      return S_OK;
    }
    *ppvObject = nullptr;
    return E_NOINTERFACE;
  }

  ULONG STDMETHODCALLTYPE AddRef() override
  {
    return ++m_refCount;
  }

  ULONG STDMETHODCALLTYPE Release() override
  {
    const ULONG c = --m_refCount;
    if (c == 0)
      delete this;
    return c;
  }

  // ISequentialStream
  HRESULT STDMETHODCALLTYPE Read(void *pv, ULONG cb, ULONG *pcbRead) override
  {
    if (!pv)
      return STG_E_INVALIDPOINTER;
    if (pcbRead)
      *pcbRead = 0;
    if (cb == 0 || m_pos >= m_fileSize)
      return S_FALSE;

    const uint64_t avail = m_fileSize - m_pos;
    const uint64_t capped = (std::min)(static_cast<uint64_t>(cb), avail);
    const uint32_t toRead = static_cast<uint32_t>((std::min)(capped, static_cast<uint64_t>(kMaxStreamReadChunk)));
    if (!ensureSocket()) {
      LOG_WARN("virtual file stream failed to connect to local sidecar read proxy 127.0.0.1:%u", kLocalReadProxyPort);
      return STG_E_READFAULT;
    }

    // Request: [clip_id: u64][file_id: u32][file_size: u64][offset: u64][len: u32]
    char req[32];
    std::memcpy(req + 0, &m_clipId, 8);
    std::memcpy(req + 8, &m_fileId, 4);
    std::memcpy(req + 12, &m_fileSize, 8);
    std::memcpy(req + 20, &m_pos, 8);
    std::memcpy(req + 28, &toRead, 4);

    if (!sendAll(m_sock, req, sizeof(req))) {
      closeSocket();
      return STG_E_READFAULT;
    }

    char respHdr[5];
    if (!recvAll(m_sock, respHdr, sizeof(respHdr))) {
      closeSocket();
      return STG_E_READFAULT;
    }

    const uint8_t status = static_cast<uint8_t>(respHdr[0]);
    uint32_t nbytes = 0;
    std::memcpy(&nbytes, respHdr + 1, 4);
    if (status != 0 || nbytes > toRead) {
      LOG_WARN("virtual file stream remote read failed status=%u nbytes=%u clip_id=%llu file_id=%u off=%llu",
               static_cast<unsigned>(status), nbytes,
               static_cast<unsigned long long>(m_clipId), m_fileId, static_cast<unsigned long long>(m_pos));
      closeSocket();
      return STG_E_READFAULT;
    }

    if (nbytes > 0 && !recvAll(m_sock, static_cast<char *>(pv), nbytes)) {
      closeSocket();
      return STG_E_READFAULT;
    }

    m_pos += nbytes;
    if (pcbRead)
      *pcbRead = nbytes;
    return (nbytes == cb) ? S_OK : S_FALSE;
  }

  HRESULT STDMETHODCALLTYPE Write(const void *, ULONG, ULONG *) override
  {
    return STG_E_ACCESSDENIED;
  }

  // IStream
  HRESULT STDMETHODCALLTYPE Seek(LARGE_INTEGER dlibMove, DWORD dwOrigin, ULARGE_INTEGER *plibNewPosition) override
  {
    int64_t base = 0;
    switch (dwOrigin) {
    case STREAM_SEEK_SET:
      base = 0;
      break;
    case STREAM_SEEK_CUR:
      base = static_cast<int64_t>(m_pos);
      break;
    case STREAM_SEEK_END:
      base = static_cast<int64_t>(m_fileSize);
      break;
    default:
      return STG_E_INVALIDFUNCTION;
    }
    const int64_t next = base + dlibMove.QuadPart;
    if (next < 0)
      return STG_E_INVALIDFUNCTION;
    m_pos = static_cast<uint64_t>(next);
    if (plibNewPosition)
      plibNewPosition->QuadPart = m_pos;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE SetSize(ULARGE_INTEGER) override
  {
    return STG_E_ACCESSDENIED;
  }

  HRESULT STDMETHODCALLTYPE CopyTo(IStream *pstm, ULARGE_INTEGER cb, ULARGE_INTEGER *pcbRead, ULARGE_INTEGER *pcbWritten) override
  {
    if (!pstm)
      return STG_E_INVALIDPOINTER;
    std::vector<char> buf(65536);
    uint64_t remaining = cb.QuadPart;
    uint64_t totalRead = 0;
    uint64_t totalWritten = 0;
    while (remaining > 0) {
      const ULONG chunk = static_cast<ULONG>((std::min)(remaining, static_cast<uint64_t>(buf.size())));
      ULONG r = 0;
      HRESULT hr = Read(buf.data(), chunk, &r);
      if (FAILED(hr))
        return hr;
      if (r == 0)
        break;
      totalRead += r;
      ULONG w = 0;
      hr = pstm->Write(buf.data(), r, &w);
      if (FAILED(hr))
        return hr;
      totalWritten += w;
      remaining -= r;
    }
    if (pcbRead)
      pcbRead->QuadPart = totalRead;
    if (pcbWritten)
      pcbWritten->QuadPart = totalWritten;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE Commit(DWORD) override { return S_OK; }
  HRESULT STDMETHODCALLTYPE Revert() override { return E_NOTIMPL; }
  HRESULT STDMETHODCALLTYPE LockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override { return STG_E_INVALIDFUNCTION; }
  HRESULT STDMETHODCALLTYPE UnlockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override { return STG_E_INVALIDFUNCTION; }

  HRESULT STDMETHODCALLTYPE Stat(STATSTG *pstatstg, DWORD) override
  {
    if (!pstatstg)
      return STG_E_INVALIDPOINTER;
    std::memset(pstatstg, 0, sizeof(STATSTG));
    pstatstg->type = STGTY_STREAM;
    pstatstg->cbSize.QuadPart = m_fileSize;
    pstatstg->grfMode = STGM_READ;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE Clone(IStream **ppstm) override
  {
    if (!ppstm)
      return E_POINTER;
    *ppstm = new RemoteFileStream(m_clipId, m_fileId, m_fileSize, m_pos);
    return S_OK;
  }

private:
  bool ensureSocket()
  {
    if (m_sock != INVALID_SOCKET)
      return true;
    SOCKET s = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (s == INVALID_SOCKET)
      return false;
    BOOL nodelay = TRUE;
    ::setsockopt(s, IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char *>(&nodelay), sizeof(nodelay));
    DWORD timeoutMs = 30000;
    ::setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char *>(&timeoutMs), sizeof(timeoutMs));
    ::setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char *>(&timeoutMs), sizeof(timeoutMs));

    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_port = htons(kLocalReadProxyPort);
    ::inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
    if (::connect(s, reinterpret_cast<sockaddr *>(&addr), sizeof(addr)) != 0) {
      ::closesocket(s);
      return false;
    }
    m_sock = s;
    return true;
  }

  void closeSocket()
  {
    if (m_sock != INVALID_SOCKET) {
      ::closesocket(m_sock);
      m_sock = INVALID_SOCKET;
    }
  }

  std::atomic<ULONG> m_refCount{1};
  uint64_t m_clipId = 0;
  uint32_t m_fileId = 0;
  uint64_t m_fileSize = 0;
  uint64_t m_pos = 0;
  SOCKET m_sock = INVALID_SOCKET;
};

class RemoteFormatEnum final : public IEnumFORMATETC
{
public:
  explicit RemoteFormatEnum(std::vector<FORMATETC> formats, size_t index = 0)
      : m_formats(std::move(formats)),
        m_index(index)
  {
  }

  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **ppvObject) override
  {
    if (!ppvObject)
      return E_POINTER;
    if (riid == IID_IUnknown || riid == IID_IEnumFORMATETC) {
      *ppvObject = static_cast<IEnumFORMATETC *>(this);
      AddRef();
      return S_OK;
    }
    *ppvObject = nullptr;
    return E_NOINTERFACE;
  }

  ULONG STDMETHODCALLTYPE AddRef() override { return ++m_refCount; }
  ULONG STDMETHODCALLTYPE Release() override
  {
    const ULONG c = --m_refCount;
    if (c == 0)
      delete this;
    return c;
  }

  HRESULT STDMETHODCALLTYPE Next(ULONG celt, FORMATETC *rgelt, ULONG *pceltFetched) override
  {
    if (!rgelt)
      return E_POINTER;
    ULONG fetched = 0;
    while (fetched < celt && m_index < m_formats.size()) {
      rgelt[fetched++] = m_formats[m_index++];
    }
    if (pceltFetched)
      *pceltFetched = fetched;
    return (fetched == celt) ? S_OK : S_FALSE;
  }

  HRESULT STDMETHODCALLTYPE Skip(ULONG celt) override
  {
    m_index = (std::min)(m_formats.size(), m_index + static_cast<size_t>(celt));
    return (m_index < m_formats.size()) ? S_OK : S_FALSE;
  }

  HRESULT STDMETHODCALLTYPE Reset() override
  {
    m_index = 0;
    return S_OK;
  }

  HRESULT STDMETHODCALLTYPE Clone(IEnumFORMATETC **ppenum) override
  {
    if (!ppenum)
      return E_POINTER;
    *ppenum = new RemoteFormatEnum(m_formats, m_index);
    return S_OK;
  }

private:
  std::atomic<ULONG> m_refCount{1};
  std::vector<FORMATETC> m_formats;
  size_t m_index = 0;
};

class RemoteFileDataObject final : public IDataObject
{
public:
  RemoteFileDataObject(uint64_t clipId, std::vector<VirtualFileEntry> entries)
      : m_clipId(clipId),
        m_entries(std::move(entries)),
        m_cfFileDescriptor(static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW))),
        m_cfFileContents(static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_FILECONTENTS))),
        m_cfPreferredDropEffect(static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT))),
        m_cfDeskflowOwnership(static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"Deskflow Ownership")))
  {
    m_formats = {
        FORMATETC{m_cfFileDescriptor, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL},
        FORMATETC{m_cfFileContents, nullptr, DVASPECT_CONTENT, -1, TYMED_ISTREAM},
        FORMATETC{m_cfPreferredDropEffect, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL},
        FORMATETC{m_cfDeskflowOwnership, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL},
    };
  }

  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **ppvObject) override
  {
    if (!ppvObject)
      return E_POINTER;
    if (riid == IID_IUnknown || riid == IID_IDataObject) {
      *ppvObject = static_cast<IDataObject *>(this);
      AddRef();
      return S_OK;
    }
    *ppvObject = nullptr;
    return E_NOINTERFACE;
  }

  ULONG STDMETHODCALLTYPE AddRef() override { return ++m_refCount; }
  ULONG STDMETHODCALLTYPE Release() override
  {
    const ULONG c = --m_refCount;
    if (c == 0)
      delete this;
    return c;
  }

  HRESULT STDMETHODCALLTYPE QueryGetData(FORMATETC *pformatetc) override
  {
    if (!pformatetc)
      return E_INVALIDARG;
    if (pformatetc->dwAspect != DVASPECT_CONTENT)
      return DV_E_DVASPECT;

    if (pformatetc->cfFormat == m_cfFileDescriptor && (pformatetc->tymed & TYMED_HGLOBAL))
      return S_OK;
    if (pformatetc->cfFormat == m_cfPreferredDropEffect && (pformatetc->tymed & TYMED_HGLOBAL))
      return S_OK;
    if (pformatetc->cfFormat == m_cfDeskflowOwnership && (pformatetc->tymed & TYMED_HGLOBAL))
      return S_OK;
    if (pformatetc->cfFormat == m_cfFileContents && (pformatetc->tymed & TYMED_ISTREAM)) {
      if (pformatetc->lindex == -1 ||
          (pformatetc->lindex >= 0 && static_cast<size_t>(pformatetc->lindex) < m_entries.size())) {
        return S_OK;
      }
      return DV_E_LINDEX;
    }
    char fmtName[128] = {};
    if (GetClipboardFormatNameA(pformatetc->cfFormat, fmtName, sizeof(fmtName)) > 0) {
      LOG_DEBUG("virtual file clipboard QueryGetData unsupported fmt=%s lindex=%ld tymed=0x%lx",
                fmtName, pformatetc->lindex, pformatetc->tymed);
    }
    return DV_E_FORMATETC;
  }

  HRESULT STDMETHODCALLTYPE GetData(FORMATETC *pformatetcIn, STGMEDIUM *pmedium) override
  {
    if (!pformatetcIn || !pmedium)
      return E_INVALIDARG;
    std::memset(pmedium, 0, sizeof(STGMEDIUM));

    if (pformatetcIn->cfFormat == m_cfFileDescriptor && (pformatetcIn->tymed & TYMED_HGLOBAL)) {
      const size_t count = m_entries.size();
      LOG_INFO("virtual file clipboard GetData(FileGroupDescriptorW) count=%zu", count);
      const size_t totalBytes = sizeof(UINT) + count * sizeof(FILEDESCRIPTORW);
      HGLOBAL hMem = GlobalAlloc(GHND, totalBytes);
      if (!hMem)
        return E_OUTOFMEMORY;
      auto *fgd = static_cast<FILEGROUPDESCRIPTORW *>(GlobalLock(hMem));
      fgd->cItems = static_cast<UINT>(count);
      for (size_t i = 0; i < count; ++i) {
        const auto &e = m_entries[i];
        FILEDESCRIPTORW &fd = fgd->fgd[i];
        fd.dwFlags = FD_ATTRIBUTES | FD_FILESIZE | FD_WRITESTIME | FD_PROGRESSUI;
        fd.dwFileAttributes = e.isDir ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
        fd.nFileSizeHigh = static_cast<DWORD>(e.size >> 32);
        fd.nFileSizeLow = static_cast<DWORD>(e.size & 0xFFFFFFFFULL);
        fd.ftLastWriteTime = unixSecondsToFileTime(e.mtime);
        const size_t copyLen = (std::min)(e.relWinPath.size(), static_cast<size_t>(MAX_PATH - 1));
        std::wmemcpy(fd.cFileName, e.relWinPath.c_str(), copyLen);
        fd.cFileName[copyLen] = L'\0';
      }
      GlobalUnlock(hMem);
      pmedium->tymed = TYMED_HGLOBAL;
      pmedium->hGlobal = hMem;
      pmedium->pUnkForRelease = nullptr;
      return S_OK;
    }

    if (pformatetcIn->cfFormat == m_cfFileContents && (pformatetcIn->tymed & TYMED_ISTREAM)) {
      const LONG idx = pformatetcIn->lindex;
      if (idx < 0 || static_cast<size_t>(idx) >= m_entries.size())
        return DV_E_LINDEX;
      const auto &e = m_entries[static_cast<size_t>(idx)];
      LOG_INFO("virtual file clipboard GetData(FileContents) idx=%ld file_id=%u size=%llu",
               idx, e.id, static_cast<unsigned long long>(e.size));
      pmedium->tymed = TYMED_ISTREAM;
      pmedium->pstm = new RemoteFileStream(m_clipId, e.id, e.size);
      pmedium->pUnkForRelease = nullptr;
      return S_OK;
    }

    if (pformatetcIn->cfFormat == m_cfPreferredDropEffect && (pformatetcIn->tymed & TYMED_HGLOBAL)) {
      HGLOBAL hMem = GlobalAlloc(GHND, sizeof(DWORD));
      if (!hMem)
        return E_OUTOFMEMORY;
      *static_cast<DWORD *>(GlobalLock(hMem)) = DROPEFFECT_COPY;
      GlobalUnlock(hMem);
      pmedium->tymed = TYMED_HGLOBAL;
      pmedium->hGlobal = hMem;
      pmedium->pUnkForRelease = nullptr;
      return S_OK;
    }

    if (pformatetcIn->cfFormat == m_cfDeskflowOwnership && (pformatetcIn->tymed & TYMED_HGLOBAL)) {
      HGLOBAL hMem = GlobalAlloc(GHND, 1);
      if (!hMem)
        return E_OUTOFMEMORY;
      pmedium->tymed = TYMED_HGLOBAL;
      pmedium->hGlobal = hMem;
      pmedium->pUnkForRelease = nullptr;
      return S_OK;
    }

    return DV_E_FORMATETC;
  }

  HRESULT STDMETHODCALLTYPE GetDataHere(FORMATETC *, STGMEDIUM *) override { return E_NOTIMPL; }
  HRESULT STDMETHODCALLTYPE GetCanonicalFormatEtc(FORMATETC *, FORMATETC *pformatetcOut) override
  {
    if (pformatetcOut)
      pformatetcOut->ptd = nullptr;
    return E_NOTIMPL;
  }
  HRESULT STDMETHODCALLTYPE SetData(FORMATETC *, STGMEDIUM *, BOOL) override { return E_NOTIMPL; }

  HRESULT STDMETHODCALLTYPE EnumFormatEtc(DWORD dwDirection, IEnumFORMATETC **ppenumFormatEtc) override
  {
    if (!ppenumFormatEtc)
      return E_POINTER;
    if (dwDirection == DATADIR_GET) {
      *ppenumFormatEtc = new RemoteFormatEnum(m_formats);
      return S_OK;
    }
    *ppenumFormatEtc = nullptr;
    return E_NOTIMPL;
  }

  HRESULT STDMETHODCALLTYPE DAdvise(FORMATETC *, DWORD, IAdviseSink *, DWORD *) override { return OLE_E_ADVISENOTSUPPORTED; }
  HRESULT STDMETHODCALLTYPE DUnadvise(DWORD) override { return OLE_E_ADVISENOTSUPPORTED; }
  HRESULT STDMETHODCALLTYPE EnumDAdvise(IEnumSTATDATA **) override { return OLE_E_ADVISENOTSUPPORTED; }

private:
  std::atomic<ULONG> m_refCount{1};
  uint64_t m_clipId = 0;
  std::vector<VirtualFileEntry> m_entries;
  CLIPFORMAT m_cfFileDescriptor = 0;
  CLIPFORMAT m_cfFileContents = 0;
  CLIPFORMAT m_cfPreferredDropEffect = 0;
  CLIPFORMAT m_cfDeskflowOwnership = 0;
  std::vector<FORMATETC> m_formats;
};

} // namespace

MSWindowsVirtualFileClipboard &MSWindowsVirtualFileClipboard::instance()
{
  static MSWindowsVirtualFileClipboard s_inst;
  return s_inst;
}

MSWindowsVirtualFileClipboard::~MSWindowsVirtualFileClipboard()
{
  if (m_hwnd) {
    PostMessageW(m_hwnd, WM_QUIT, 0, 0);
  }
  if (m_staThread.joinable()) {
    m_staThread.join();
  }
}

void MSWindowsVirtualFileClipboard::ensureThreadStarted()
{
  bool expected = false;
  if (!m_started.compare_exchange_strong(expected, true))
    return;

  m_staThread = std::thread(&MSWindowsVirtualFileClipboard::staThreadMain, this);
  // Wait briefly until the hidden message window is created
  for (int i = 0; i < 50 && !m_hwnd; ++i) {
    Sleep(5);
  }
}

void MSWindowsVirtualFileClipboard::setRemoteManifest(const std::string &manifestJson)
{
  if (manifestJson.empty())
    return;
  ensureThreadStarted();
  {
    std::scoped_lock lock{m_mutex};
    m_pendingJson = manifestJson;
  }
  if (m_hwnd) {
    PostMessageW(m_hwnd, kMsgApplyManifest, 0, 0);
  }
}

LRESULT CALLBACK MSWindowsVirtualFileClipboard::wndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam)
{
  if (msg == kMsgApplyManifest) {
    auto *self = reinterpret_cast<MSWindowsVirtualFileClipboard *>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    if (self)
      self->applyPendingManifestOnSta();
    return 0;
  }
  if (msg == kMsgExportOleFiles) {
    auto *self = reinterpret_cast<MSWindowsVirtualFileClipboard *>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    auto *out = reinterpret_cast<std::string *>(lParam);
    if (self && out)
      *out = self->exportOleFilesOnSta();
    return 0;
  }
  return DefWindowProcW(hwnd, msg, wParam, lParam);
}

void MSWindowsVirtualFileClipboard::staThreadMain()
{
  // Allow Medium-IL Explorer to call into our IDataObject/IStream even when
  // deskflow-core.exe is launched by the SYSTEM deskflow-daemon service.
  HRESULT secHr = CoInitializeSecurity(
      nullptr, -1, nullptr, nullptr, RPC_C_AUTHN_LEVEL_NONE, RPC_C_IMP_LEVEL_IMPERSONATE, nullptr, EOAC_NONE, nullptr
  );
  LOG_DEBUG("virtual file clipboard CoInitializeSecurity hr=0x%lx", static_cast<unsigned long>(secHr));

  HRESULT hr = OleInitialize(nullptr);
  if (FAILED(hr)) {
    LOG_WARN("virtual file clipboard: OleInitialize failed hr=0x%lx", static_cast<unsigned long>(hr));
    return;
  }

  WNDCLASSW wc{};
  wc.lpfnWndProc = &MSWindowsVirtualFileClipboard::wndProc;
  wc.hInstance = GetModuleHandleW(nullptr);
  wc.lpszClassName = L"DeskflowVirtualFileClipboardMsgWnd";
  RegisterClassW(&wc);

  HWND hwnd = CreateWindowExW(
      0, wc.lpszClassName, L"", 0, 0, 0, 0, 0, HWND_MESSAGE, nullptr, wc.hInstance, nullptr
  );
  if (hwnd) {
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
    m_hwnd = hwnd;
  }

  MSG msg;
  while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
    TranslateMessage(&msg);
    DispatchMessageW(&msg);
  }

  OleSetClipboard(nullptr);
  if (m_hwnd) {
    DestroyWindow(m_hwnd);
    m_hwnd = nullptr;
  }
  OleUninitialize();
}

void MSWindowsVirtualFileClipboard::applyPendingManifestOnSta()
{
  std::string json;
  {
    std::scoped_lock lock{m_mutex};
    json = std::move(m_pendingJson);
    m_pendingJson.clear();
  }
  if (json.empty())
    return;

  const QJsonDocument doc = QJsonDocument::fromJson(QByteArray::fromStdString(json));
  if (!doc.isObject())
    return;
  const QJsonObject root = doc.object();
  const uint64_t clipId = static_cast<uint64_t>(root.value("clip_id").toDouble(0));
  const QJsonArray arr = root.value("entries").toArray();
  if (clipId == 0 || arr.isEmpty())
    return;

  std::vector<VirtualFileEntry> entries;
  entries.reserve(static_cast<size_t>(arr.size()));
  for (const QJsonValue &v : arr) {
    if (!v.isObject())
      continue;
    const QJsonObject o = v.toObject();
    VirtualFileEntry e;
    e.id = static_cast<uint32_t>(o.value("id").toInt(0));
    QString rel = o.value("rel").toString();
    rel.replace('/', '\\');
    e.relWinPath = rel.toStdWString();
    e.isDir = o.value("is_dir").toBool(false);
    e.size = static_cast<uint64_t>(o.value("size").toDouble(0));
    e.mtime = static_cast<int64_t>(o.value("mtime").toDouble(0));
    if (!e.relWinPath.empty())
      entries.push_back(std::move(e));
  }
  if (entries.empty())
    return;

  const size_t entryCount = entries.size();
  auto *dataObj = new RemoteFileDataObject(clipId, std::move(entries));
  HRESULT hr = E_FAIL;
  for (int attempt = 0; attempt < 15; ++attempt) {
    hr = OleSetClipboard(dataObj);
    if (SUCCEEDED(hr))
      break;
    if (hr != CLIPBRD_E_CANT_OPEN)
      break;
    Sleep(20);
  }
  dataObj->Release();
  if (SUCCEEDED(hr)) {
    LOG_INFO(
        "virtual file clipboard set on Windows (clip_id=%llu, entries=%zu)",
        static_cast<unsigned long long>(clipId), entryCount
    );
  } else {
    LOG_WARN("OleSetClipboard failed for virtual files after retries: hr=0x%lx", static_cast<unsigned long>(hr));
  }
}


std::string MSWindowsVirtualFileClipboard::exportOleClipboardFiles()
{
  ensureThreadStarted();
  if (!m_hwnd) {
    LOG_WARN("exportOleClipboardFiles: STA message window not initialized");
    return {};
  }
  std::string out;
  SendMessageW(m_hwnd, kMsgExportOleFiles, 0, reinterpret_cast<LPARAM>(&out));
  return out;
}

std::string MSWindowsVirtualFileClipboard::exportOleFilesOnSta()
{
  HWND ownerHwnd = GetClipboardOwner();
  char ownerClass[128] = "(none)";
  DWORD ownerPid = 0;
  if (ownerHwnd) {
    GetClassNameA(ownerHwnd, ownerClass, sizeof(ownerClass));
    GetWindowThreadProcessId(ownerHwnd, &ownerPid);
  }
  const int totalFmts = CountClipboardFormats();

  IDataObject *dataObj = nullptr;
  HRESULT hrOle = OleGetClipboard(&dataObj);
  if (FAILED(hrOle) || !dataObj) {
    LOG_INFO(
        "exportOleFilesOnSta: OleGetClipboard failed hr=0x%lx owner=%s(pid=%lu) countFmts=%d",
        static_cast<unsigned long>(hrOle), ownerClass, static_cast<unsigned long>(ownerPid), totalFmts
    );
    return {};
  }

  QJsonArray paths;

  // 1) Try CF_HDROP via IDataObject::GetData
  FORMATETC feDrop{CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  STGMEDIUM medDrop{};
  HRESULT hrDrop = dataObj->GetData(&feDrop, &medDrop);
  if (SUCCEEDED(hrDrop)) {
    if (medDrop.tymed == TYMED_HGLOBAL && medDrop.hGlobal) {
      auto hDrop = static_cast<HDROP>(medDrop.hGlobal);
      const UINT count = DragQueryFileW(hDrop, 0xFFFFFFFFu, nullptr, 0);
      for (UINT i = 0; i < count; ++i) {
        const UINT len = DragQueryFileW(hDrop, i, nullptr, 0);
        if (len == 0)
          continue;
        std::wstring buf(len + 1, L'\0');
        DragQueryFileW(hDrop, i, buf.data(), len + 1);
        paths.append(QString::fromWCharArray(buf.c_str(), static_cast<qsizetype>(len)));
      }
    }
    ReleaseStgMedium(&medDrop);
  }

  // 2) Fallback: Try CFSTR_SHELLIDLIST (CIDA)
  HRESULT hrIdl = S_FALSE;
  if (paths.isEmpty()) {
    const CLIPFORMAT cfShellIdList = static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_SHELLIDLIST));
    FORMATETC feIdl{cfShellIdList, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
    STGMEDIUM medIdl{};
    hrIdl = dataObj->GetData(&feIdl, &medIdl);
    if (SUCCEEDED(hrIdl)) {
      if (medIdl.tymed == TYMED_HGLOBAL && medIdl.hGlobal) {
        const auto *cida = static_cast<const CIDA *>(GlobalLock(medIdl.hGlobal));
        if (cida && cida->cidl > 0) {
          const auto *base = reinterpret_cast<const BYTE *>(cida);
          const auto *parentPidl = reinterpret_cast<LPCITEMIDLIST>(base + cida->aoffset[0]);
          for (UINT i = 1; i <= cida->cidl; ++i) {
            const auto *childPidl = reinterpret_cast<LPCITEMIDLIST>(base + cida->aoffset[i]);
            LPITEMIDLIST fullPidl = ILCombine(parentPidl, childPidl);
            if (fullPidl) {
              wchar_t pathBuf[MAX_PATH] = {};
              if (SHGetPathFromIDListW(fullPidl, pathBuf) && pathBuf[0] != L'\0') {
                paths.append(QString::fromWCharArray(pathBuf));
              }
              ILFree(fullPidl);
            }
          }
        }
        GlobalUnlock(medIdl.hGlobal);
      }
      ReleaseStgMedium(&medIdl);
    }
  }

  // 3) Fallback: Try FileNameW (single file path)
  HRESULT hrFnW = S_FALSE;
  if (paths.isEmpty()) {
    const CLIPFORMAT cfFileNameW = static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"FileNameW"));
    FORMATETC feFnW{cfFileNameW, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
    STGMEDIUM medFnW{};
    hrFnW = dataObj->GetData(&feFnW, &medFnW);
    if (SUCCEEDED(hrFnW)) {
      if (medFnW.tymed == TYMED_HGLOBAL && medFnW.hGlobal) {
        const auto *wstr = static_cast<const wchar_t *>(GlobalLock(medFnW.hGlobal));
        if (wstr && wstr[0] != L'\0') {
          paths.append(QString::fromWCharArray(wstr));
        }
        GlobalUnlock(medFnW.hGlobal);
      }
      ReleaseStgMedium(&medFnW);
    }
  }

  if (paths.isEmpty()) {
    IEnumFORMATETC *enumFmt = nullptr;
    HRESULT hrEnum = dataObj->EnumFormatEtc(DATADIR_GET, &enumFmt);
    std::string fmts;
    if (SUCCEEDED(hrEnum) && enumFmt) {
      FORMATETC fe{};
      ULONG fetched = 0;
      int n = 0;
      while (enumFmt->Next(1, &fe, &fetched) == S_OK && fetched == 1 && n < 12) {
        char nameBuf[128] = {};
        if (GetClipboardFormatNameA(fe.cfFormat, nameBuf, sizeof(nameBuf)) > 0) {
          fmts += nameBuf;
        } else {
          fmts += std::to_string(fe.cfFormat);
        }
        fmts += ",";
        ++n;
      }
      enumFmt->Release();
    }
    LOG_INFO(
        "exportOleFilesOnSta: no files extracted; owner=%s(pid=%lu) countFmts=%d hrDrop=0x%lx hrIdl=0x%lx hrFnW=0x%lx hrEnum=0x%lx enumFmts=%s",
        ownerClass, static_cast<unsigned long>(ownerPid), totalFmts,
        static_cast<unsigned long>(hrDrop), static_cast<unsigned long>(hrIdl),
        static_cast<unsigned long>(hrFnW), static_cast<unsigned long>(hrEnum), fmts.c_str()
    );
    dataObj->Release();
    return {};
  }

  dataObj->Release();

  QJsonObject req;
  req.insert("cmd", "clip_export_files");
  req.insert("paths", paths);
  const std::string reqLine = QJsonDocument(req).toJson(QJsonDocument::Compact).toStdString();
  std::string reply;
  if (!WindowSidecarClient::sendCommandAndReadReply(24810, reqLine, reply, 3000)) {
    WindowSidecarClient::ensureSidecarRunning(true, 24810);
    if (!WindowSidecarClient::sendCommandAndReadReply(24810, reqLine, reply, 3000)) {
      LOG_WARN("failed to export Windows OLE clipboard files via sidecar on 127.0.0.1:24810");
      return {};
    }
  }
  const QJsonDocument respDoc = QJsonDocument::fromJson(QByteArray::fromStdString(reply));
  if (!respDoc.isObject() || !respDoc.object().value("ok").toBool(false)) {
    LOG_WARN("windows sidecar clip_export_files (OLE) failed: %s", reply.c_str());
    return {};
  }
  const QJsonObject manifestObj = respDoc.object().value("manifest").toObject();
  if (manifestObj.isEmpty())
    return {};
  std::string manifestJson = QJsonDocument(manifestObj).toJson(QJsonDocument::Compact).toStdString();
  LOG_INFO(
      "exported %lld Windows OLE clipboard file(s) via sidecar (manifest %zu bytes)",
      static_cast<long long>(paths.size()), manifestJson.size()
  );
  return manifestJson;
}

} // namespace deskflow
