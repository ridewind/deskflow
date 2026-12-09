/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "deskflow/WindowSidecarClient.h"

#include "base/Log.h"

#include <chrono>
#include <cstring>
#include <filesystem>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <Windows.h>
#else
#include <arpa/inet.h>
#include <cctype>
#include <csignal>
#include <fcntl.h>
#include <fstream>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>
#endif

namespace deskflow {

namespace {

std::mutex g_sidecarProcMutex;
std::mutex g_fileHubTargetMutex;
std::string g_fileHubHost;
uint16_t g_fileHubPort = 0;
#ifdef _WIN32
HANDLE g_managedSidecarProcess = nullptr;
#else
pid_t g_managedSidecarPid = -1;
#endif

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

bool isPortListening(uint16_t port)
{
  intptr_t fd = connectLoopback(port, 40);
  if (fd >= 0) {
    closeSocketFd(fd);
    return true;
  }
  return false;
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

bool WindowSidecarClient::ensureSidecarRunning(bool serverMode, uint16_t controlPort)
{
  if (isPortListening(controlPort)) {
    return true;
  }

  std::lock_guard<std::mutex> lock(g_sidecarProcMutex);
  if (isPortListening(controlPort)) {
    return true;
  }

#ifdef _WIN32
  if (g_managedSidecarProcess != nullptr) {
    DWORD exitCode = 0;
    if (GetExitCodeProcess(g_managedSidecarProcess, &exitCode) && exitCode == STILL_ACTIVE) {
      return true;
    }
    CloseHandle(g_managedSidecarProcess);
    g_managedSidecarProcess = nullptr;
  }

  wchar_t exePathBuf[MAX_PATH] = {};
  if (GetModuleFileNameW(nullptr, exePathBuf, MAX_PATH) == 0) {
    return false;
  }

  std::filesystem::path dir = std::filesystem::path(exePathBuf).parent_path();
  std::filesystem::path sidecarExe = dir / L"deskflow-window-sidecar.exe";
  if (!std::filesystem::exists(sidecarExe)) {
    return false;
  }

  std::wstring cmdLine = L"\"" + sidecarExe.wstring() + L"\" --mode " + (serverMode ? L"server" : L"client");
  STARTUPINFOW si{};
  si.cb = sizeof(si);
  wchar_t desktopName[] = L"winsta0\\default";
  si.lpDesktop = desktopName;
  PROCESS_INFORMATION pi{};

  bool startedAsUser = false;
  if (HWND shellWnd = GetShellWindow()) {
    DWORD explorerPid = 0;
    GetWindowThreadProcessId(shellWnd, &explorerPid);
    if (explorerPid != 0) {
      if (HANDLE hExplorer = OpenProcess(PROCESS_QUERY_INFORMATION, FALSE, explorerPid)) {
        HANDLE hUserToken = nullptr;
        if (OpenProcessToken(hExplorer, TOKEN_DUPLICATE | TOKEN_QUERY, &hUserToken)) {
          HANDLE hPrimaryToken = nullptr;
          if (DuplicateTokenEx(
                  hUserToken, MAXIMUM_ALLOWED, nullptr, SecurityImpersonation, TokenPrimary, &hPrimaryToken
              )) {
            std::wstring cmdCopy = cmdLine;
            if (CreateProcessAsUserW(
                    hPrimaryToken, sidecarExe.c_str(), cmdCopy.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW,
                    nullptr, dir.c_str(), &si, &pi
                )) {
              startedAsUser = true;
              LOG_INFO("auto-started bundled sidecar as desktop user (pid=%lu)", pi.dwProcessId);
            }
            CloseHandle(hPrimaryToken);
          }
          CloseHandle(hUserToken);
        }
        CloseHandle(hExplorer);
      }
    }
  }

  if (!startedAsUser) {
    si.lpDesktop = nullptr;
    if (!CreateProcessW(
            sidecarExe.c_str(), cmdLine.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW, nullptr, dir.c_str(), &si, &pi
        )) {
      LOG_WARN("failed to auto-start windows sidecar: error=%lu", GetLastError());
      return false;
    }
    LOG_INFO("auto-started bundled sidecar silently (pid=%lu)", pi.dwProcessId);
  }

  CloseHandle(pi.hThread);
  g_managedSidecarProcess = pi.hProcess;
#else
  if (g_managedSidecarPid > 0) {
    int status = 0;
    if (waitpid(g_managedSidecarPid, &status, WNOHANG) == 0) {
      return true;
    }
    g_managedSidecarPid = -1;
  }

  char exePathBuf[4096] = {};
  const ssize_t len = ::readlink("/proc/self/exe", exePathBuf, sizeof(exePathBuf) - 1);
  if (len <= 0) {
    return false;
  }
  exePathBuf[len] = '\0';

  std::filesystem::path dir = std::filesystem::path(exePathBuf).parent_path();
  std::filesystem::path sidecarBin = dir / "deskflow-window-sidecar";
  if (!std::filesystem::exists(sidecarBin)) {
    LOG_WARN("bundled linux sidecar binary not found at %s", sidecarBin.c_str());
    return false;
  }

  const pid_t pid = ::fork();
  if (pid < 0) {
    LOG_WARN("failed to fork for linux sidecar");
    return false;
  }
  if (pid == 0) {
    // Deskflow's ArchMultithreadPosix blocks SIGTERM/SIGINT/SIGHUP in all threads;
    // unblock them in the child so the sidecar responds cleanly to SIGTERM.
    sigset_t emptySet;
    sigemptyset(&emptySet);
    ::sigprocmask(SIG_SETMASK, &emptySet, nullptr);
    ::signal(SIGTERM, SIG_DFL);
    ::signal(SIGINT, SIG_DFL);
    ::signal(SIGHUP, SIG_DFL);

    // Detach stdio from deskflow-core's QProcess pipe so restarting core never leaves
    // the sidecar with a broken stderr pipe (which would cause EPIPE panics).
    const int devNull = ::open("/dev/null", O_RDWR);
    if (devNull >= 0) {
      ::dup2(devNull, STDIN_FILENO);
      ::dup2(devNull, STDOUT_FILENO);
      ::dup2(devNull, STDERR_FILENO);
      if (devNull > STDERR_FILENO) {
        ::close(devNull);
      }
    }

    std::string binStr = sidecarBin.string();
    std::string modeArg = serverMode ? "server" : "client";
    char *const argv[] = {
        const_cast<char *>(binStr.c_str()),
        const_cast<char *>("--mode"),
        const_cast<char *>(modeArg.c_str()),
        nullptr,
    };
    ::execv(binStr.c_str(), argv);
    ::_exit(127);
  }

  g_managedSidecarPid = pid;
  LOG_INFO("auto-started bundled linux sidecar (pid=%d)", static_cast<int>(pid));
#endif

  bool ready = false;
  for (int i = 0; i < 25; ++i) {
    if (isPortListening(controlPort)) {
      ready = true;
      break;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
  }
  if (!ready) {
    ready = isPortListening(controlPort);
  }
  if (!ready) {
    LOG_WARN("sidecar started but control port 127.0.0.1:%u is not listening yet", controlPort);
    return false;
  }

  if (!serverMode) {
    std::string hubHost;
    uint16_t hubPort = 0;
    {
      std::lock_guard<std::mutex> hubLock(g_fileHubTargetMutex);
      hubHost = g_fileHubHost;
      hubPort = g_fileHubPort;
    }
    if (!hubHost.empty() && hubPort > 0) {
      std::string cmd = "{\"cmd\":\"file_hub_connect\",\"host\":\"" + hubHost + "\",\"port\":" +
                        std::to_string(hubPort) + "}";
      std::string reply;
      sendCommandAndReadReply(controlPort, cmd, reply, 500);
    }
  }
  return true;
}

void WindowSidecarClient::stopManagedSidecar()
{
  std::lock_guard<std::mutex> lock(g_sidecarProcMutex);
#ifdef _WIN32
  if (g_managedSidecarProcess != nullptr) {
    TerminateProcess(g_managedSidecarProcess, 0);
    CloseHandle(g_managedSidecarProcess);
    g_managedSidecarProcess = nullptr;
    LOG_INFO("stopped managed windows sidecar");
  }
#else
  if (g_managedSidecarPid > 0) {
    const pid_t pid = g_managedSidecarPid;
    ::kill(pid, SIGTERM);
    int status = 0;
    bool exited = false;
    for (int i = 0; i < 25; ++i) {
      if (::waitpid(pid, &status, WNOHANG) == pid) {
        exited = true;
        break;
      }
      std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    if (!exited) {
      ::kill(pid, SIGKILL);
      ::waitpid(pid, &status, 0);
    }
    g_managedSidecarPid = -1;
    LOG_INFO("stopped managed linux sidecar (pid=%d, forced=%d)", static_cast<int>(pid), exited ? 0 : 1);
  }
#endif
}

void WindowSidecarClient::setFileHubTarget(const std::string &host, uint16_t port)
{
  std::lock_guard<std::mutex> lock(g_fileHubTargetMutex);
  g_fileHubHost = host;
  g_fileHubPort = port;
}

bool WindowSidecarClient::restartSidecar(bool serverMode, uint16_t controlPort)
{
  LOG_WARN("restarting sidecar on 127.0.0.1:%u (serverMode=%d)", controlPort, serverMode ? 1 : 0);
  stopManagedSidecar();

  if (isPortListening(controlPort)) {
    std::string reply;
    sendCommandAndReadReply(controlPort, "{\"cmd\":\"shutdown\"}", reply, 300);
    for (int i = 0; i < 25 && isPortListening(controlPort); ++i) {
      std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
  }

#if !defined(_WIN32) && !defined(__APPLE__)
  if (isPortListening(controlPort)) {
    // Terminate any orphaned deskflow-window-sidecar process owned by the current user
    const uid_t myUid = ::getuid();
    const pid_t myPid = ::getpid();
    const std::string targetMode = serverMode ? "server" : "client";
    std::vector<pid_t> orphanPids;

    std::error_code ec;
    for (const auto &entry : std::filesystem::directory_iterator("/proc", ec)) {
      const std::string name = entry.path().filename().string();
      if (name.empty() || !std::isdigit(static_cast<unsigned char>(name[0]))) {
        continue;
      }
      pid_t pid = 0;
      try {
        pid = static_cast<pid_t>(std::stol(name));
      } catch (...) {
        continue;
      }
      if (pid <= 1 || pid == myPid) {
        continue;
      }
      struct stat st{};
      if (::stat(entry.path().c_str(), &st) != 0 || st.st_uid != myUid) {
        continue;
      }
      std::ifstream cmdFile(entry.path() / "cmdline", std::ios::binary);
      if (!cmdFile) {
        continue;
      }
      std::string cmdline((std::istreambuf_iterator<char>(cmdFile)), std::istreambuf_iterator<char>());
      if (cmdline.find("deskflow-window-sidecar") != std::string::npos &&
          cmdline.find(targetMode) != std::string::npos) {
        orphanPids.push_back(pid);
      }
    }

    for (pid_t pid : orphanPids) {
      LOG_WARN("terminating orphaned linux sidecar (pid=%d)", static_cast<int>(pid));
      ::kill(pid, SIGTERM);
    }
    for (int i = 0; i < 20 && isPortListening(controlPort); ++i) {
      std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    if (isPortListening(controlPort)) {
      for (pid_t pid : orphanPids) {
        if (::kill(pid, 0) == 0) {
          LOG_WARN("force-killing unresponsive orphaned linux sidecar (pid=%d)", static_cast<int>(pid));
          ::kill(pid, SIGKILL);
        }
      }
      for (int i = 0; i < 25 && isPortListening(controlPort); ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
      }
    }
  }
#endif

  return ensureSidecarRunning(serverMode, controlPort);
}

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
