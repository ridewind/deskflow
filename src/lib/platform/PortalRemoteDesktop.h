/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2024 Synergy App Ltd
 * SPDX-FileCopyrightText: (C) 2022 Red Hat, Inc.
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include "mt/Thread.h"
#include "platform/EiComputer.h"

#include <glib.h>
#include <libportal/portal.h>

#include <QByteArray>
#include <atomic>

namespace deskflow {

class PortalRemoteDesktop
{
public:
  PortalRemoteDesktop(EiComputer *computer, IEventQueue *events);
  ~PortalRemoteDesktop();

  void claimClipboard() const;
  void requestReconnect();

private:
  void glibThread(const void *);
  gboolean timeoutHandler() const;
  gboolean initSession();
  void handleInitSession(GObject *object, GAsyncResult *res);
  void handleSessionStarted(GObject *object, GAsyncResult *res);
  void handleSessionClosed(XdpSession *session);
  void handleSelectionTransfer(XdpSession *session, const char *mimeType, uint32_t serial) const;
  void handleSelectionOwnerChanged(XdpSession *session, char **mimeTypes, gboolean isOwner) const;
  void reconnect(unsigned int timeout = 1000);
  void teardownAndReconnect();
  void cancelClipboardRetry() const;
  void cancelClaimRetry() const;
  void performClaimClipboard() const;

  static void handleSessionClosedCallback(XdpSession *session, gpointer data)
  {
    static_cast<PortalRemoteDesktop *>(data)->handleSessionClosed(session);
  }

  static void selectionTransferCallback(XdpSession *session, const char *mimeType, uint32_t serial, gpointer data)
  {
    static_cast<PortalRemoteDesktop *>(data)->handleSelectionTransfer(session, mimeType, serial);
  }

  static void selectionOwnerChangedCallback(XdpSession *session, char **mimeTypes, gboolean isOwner, gpointer data)
  {
    static_cast<PortalRemoteDesktop *>(data)->handleSelectionOwnerChanged(session, mimeTypes, isOwner);
  }

private:
  EiComputer *m_computer;
  IEventQueue *m_events;

  Thread *m_glibThread;
  GMainLoop *m_glibMainLoop = nullptr;

  XdpPortal *m_portal = nullptr;
  XdpSession *m_session = nullptr;
  char *m_sessionRestoreToken = nullptr;

  guint m_sessionSignalId = 0;
  guint m_selectionTransferSignalId = 0;
  guint m_selectionOwnerChangedSignalId = 0;

  /// The number of successful sessions we've had already
  guint m_sessionIteration = 0;
  std::atomic<bool> m_reconnectPending{false};
  mutable guint m_clipboardRetrySourceId = 0;
  mutable char **m_pendingRetryMimes = nullptr;
  mutable std::atomic<bool> m_claimPending{false};
  mutable std::atomic<bool> m_claimIdleQueued{false};
  mutable guint m_claimRetrySourceId = 0;
  mutable int m_claimRetryCount = 0;
};

} // namespace deskflow
