/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <mutex>
#include <string>
#include <thread>

namespace deskflow {

//! Lightweight loopback (127.0.0.1) JSON-Lines TCP client + managed process helper for Deskflow <-> Rust Sidecar IPC
class WindowSidecarClient
{
public:
  using LineCallback = std::function<void(const std::string &)>;

  WindowSidecarClient() = default;
  ~WindowSidecarClient();

  WindowSidecarClient(const WindowSidecarClient &) = delete;
  WindowSidecarClient &operator=(const WindowSidecarClient &) = delete;

  //! Ensure bundled deskflow-window-sidecar(.exe) is running if controlPort is not yet listening
  static bool ensureSidecarRunning(bool serverMode, uint16_t controlPort);

  //! Terminate any sidecar child process spawned by ensureSidecarRunning()
  static void stopManagedSidecar();

  //! Stop any managed or orphaned sidecar on controlPort and start a fresh instance
  static bool restartSidecar(bool serverMode, uint16_t controlPort);

  //! Remember remote FileHub target so restarted client sidecars reconnect automatically
  static void setFileHubTarget(const std::string &host, uint16_t port);

  //! One-shot request/response on 127.0.0.1:\p port (used by Windows Server -> Sidecar server)
  static bool sendCommandAndReadReply(
      uint16_t port, const std::string &jsonLine, std::string &replyLine, int timeoutMs = 250
  );

  //! Ensure persistent bidirectional connection to 127.0.0.1:\p port and send \p jsonLine
  bool sendPersistentLine(uint16_t port, const std::string &jsonLine, LineCallback onLine);

  //! Close any active persistent connection and join reader thread
  void disconnect();

private:
  void readerLoop(intptr_t sockFd, LineCallback onLine);

  std::mutex m_mutex;
  intptr_t m_sock = -1;
  std::atomic<bool> m_stop{false};
  std::thread m_readerThread;
};

} // namespace deskflow
