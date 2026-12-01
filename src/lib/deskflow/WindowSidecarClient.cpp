/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "deskflow/WindowSidecarClient.h"

#include "base/Log.h"

#include <cstring>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>
#endif

namespace deskflow {

namespace {

void closeSocketFd(intptr_t fd)
{
  if (fd < 0) {
    return;
  }
#ifdef _WIN32
  ::closesocket(static_cast<SOCKET>(fd));
#else
  ::close(static_cast<int>(fd));
#endif
}

intptr_t connectLoopback(uint16_t port, int timeoutMs)
{
#ifdef _WIN32
  SOCKET s = ::socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
  if (s == INVALID_SOCKET) {
    return -1;
  }
  int flag = 1;
  ::setsockopt(s, IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char *>(&flag), sizeof(flag));
  if (timeoutMs > 0) {
    DWORD tv = static_cast<DWORD>(timeoutMs);
    ::setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char *>(&tv), sizeof(tv));
    ::setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char *>(&tv), sizeof(tv));
  }
  sockaddr_in addr{};
  addr.sin_family = AF_INET;
  addr.sin_port = htons(port);
  ::inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
  if (::connect(s, reinterpret_cast<const sockaddr *>(&addr), sizeof(addr)) != 0) {
    ::closesocket(s);
    return -1;
  }
  return static_cast<intptr_t>(s);
#else
  int s = ::socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0) {
    return -1;
  }
  int flag = 1;
  ::setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &flag, sizeof(flag));
  if (timeoutMs > 0) {
    timeval tv{};
    tv.tv_sec = timeoutMs / 1000;
    tv.tv_usec = (timeoutMs % 1000) * 1000;
    ::setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    ::setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
  }
  sockaddr_in addr{};
  addr.sin_family = AF_INET;
  addr.sin_port = htons(port);
  ::inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
  if (::connect(s, reinterpret_cast<const sockaddr *>(&addr), sizeof(addr)) != 0) {
    ::close(s);
    return -1;
  }
  return static_cast<intptr_t>(s);
#endif
}

bool sendAll(intptr_t fd, const std::string &payload)
{
  size_t total = 0;
  while (total < payload.size()) {
#ifdef _WIN32
    int sent = ::send(
        static_cast<SOCKET>(fd), payload.data() + total, static_cast<int>(payload.size() - total), 0
    );
#else
    ssize_t sent = ::send(static_cast<int>(fd), payload.data() + total, payload.size() - total, 0);
#endif
    if (sent <= 0) {
      return false;
    }
    total += static_cast<size_t>(sent);
  }
  return true;
}

} // namespace

WindowSidecarClient::~WindowSidecarClient()
{
  disconnect();
}

bool WindowSidecarClient::sendCommandAndReadReply(
    uint16_t port, const std::string &jsonLine, std::string &replyLine, int timeoutMs
)
{
  intptr_t fd = connectLoopback(port, timeoutMs);
  if (fd < 0) {
    return false;
  }

  std::string wire = jsonLine;
  if (wire.empty() || wire.back() != '\n') {
    wire.push_back('\n');
  }

  if (!sendAll(fd, wire)) {
    closeSocketFd(fd);
    return false;
  }

  replyLine.clear();
  char buf[512];
  while (true) {
#ifdef _WIN32
    int n = ::recv(static_cast<SOCKET>(fd), buf, static_cast<int>(sizeof(buf)), 0);
#else
    ssize_t n = ::recv(static_cast<int>(fd), buf, sizeof(buf), 0);
#endif
    if (n <= 0) {
      break;
    }
    for (int i = 0; i < n; ++i) {
      if (buf[i] == '\n') {
        closeSocketFd(fd);
        return true;
      }
      if (buf[i] != '\r') {
        replyLine.push_back(buf[i]);
      }
    }
  }

  closeSocketFd(fd);
  return !replyLine.empty();
}

bool WindowSidecarClient::sendPersistentLine(uint16_t port, const std::string &jsonLine, LineCallback onLine)
{
  std::lock_guard<std::mutex> lock(m_mutex);
  if (m_sock < 0) {
    if (m_readerThread.joinable()) {
      m_stop.store(true);
      m_readerThread.join();
    }
    m_stop.store(false);
    intptr_t fd = connectLoopback(port, 0);
    if (fd < 0) {
      return false;
    }
    m_sock = fd;
    m_readerThread = std::thread(&WindowSidecarClient::readerLoop, this, fd, std::move(onLine));
  }

  std::string wire = jsonLine;
  if (wire.empty() || wire.back() != '\n') {
    wire.push_back('\n');
  }

  if (!sendAll(m_sock, wire)) {
    closeSocketFd(m_sock);
    m_sock = -1;
    return false;
  }
  return true;
}

void WindowSidecarClient::disconnect()
{
  m_stop.store(true);
  {
    std::lock_guard<std::mutex> lock(m_mutex);
    if (m_sock >= 0) {
#ifdef _WIN32
      ::shutdown(static_cast<SOCKET>(m_sock), SD_BOTH);
#else
      ::shutdown(static_cast<int>(m_sock), SHUT_RDWR);
#endif
      closeSocketFd(m_sock);
      m_sock = -1;
    }
  }
  if (m_readerThread.joinable()) {
    m_readerThread.join();
  }
}

void WindowSidecarClient::readerLoop(intptr_t sockFd, LineCallback onLine)
{
  std::string line;
  char buf[1024];
  while (!m_stop.load()) {
#ifdef _WIN32
    int n = ::recv(static_cast<SOCKET>(sockFd), buf, static_cast<int>(sizeof(buf)), 0);
#else
    ssize_t n = ::recv(static_cast<int>(sockFd), buf, sizeof(buf), 0);
#endif
    if (n <= 0) {
      break;
    }
    for (int i = 0; i < n; ++i) {
      if (buf[i] == '\n') {
        if (!line.empty() && onLine) {
          onLine(line);
        }
        line.clear();
      } else if (buf[i] != '\r') {
        line.push_back(buf[i]);
      }
    }
  }

  std::lock_guard<std::mutex> lock(m_mutex);
  if (m_sock == sockFd) {
    closeSocketFd(m_sock);
    m_sock = -1;
  }
}

} // namespace deskflow
