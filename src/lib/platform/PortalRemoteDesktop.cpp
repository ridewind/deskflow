/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2024 - 2025 Deskflow Developers
 * SPDX-FileCopyrightText: (C) 2024, 2026 Synergy App Ltd
 * SPDX-FileCopyrightText: (C) 2022 Red Hat, Inc.
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "platform/PortalRemoteDesktop.h"

#include "base/Log.h"
#include "base/TMethodJob.h"
#include "common/Settings.h"

#ifdef HAVE_LIBPORTAL_CLIPBOARD
#include "platform/PortalClipboard.h"
#endif

namespace deskflow {

PortalRemoteDesktop::PortalRemoteDesktop(EiComputer *computer, IEventQueue *events)
    : m_computer{computer},
      m_events{events},
      m_portal{xdp_portal_new()}
{
  m_glibMainLoop = g_main_loop_new(nullptr, true);

  auto tMethodJob = new TMethodJob<PortalRemoteDesktop>(this, &PortalRemoteDesktop::glibThread);
  m_glibThread = new Thread(tMethodJob);

  reconnect(0);
}

PortalRemoteDesktop::~PortalRemoteDesktop()
{
  if (g_main_loop_is_running(m_glibMainLoop))
    g_main_loop_quit(m_glibMainLoop);

  if (m_glibThread != nullptr) {
    m_glibThread->cancel();
    m_glibThread->wait();
    delete m_glibThread;
    m_glibThread = nullptr;

    g_main_loop_unref(m_glibMainLoop);
    m_glibMainLoop = nullptr;
  }

  cancelClipboardRetry();
  cancelClaimRetry();
  if (m_sessionSignalId)
    g_signal_handler_disconnect(m_session, m_sessionSignalId);
  if (m_selectionTransferSignalId)
    g_signal_handler_disconnect(m_session, m_selectionTransferSignalId);
  if (m_selectionOwnerChangedSignalId)
    g_signal_handler_disconnect(m_session, m_selectionOwnerChangedSignalId);
  if (m_session)
    g_object_unref(m_session);
  g_object_unref(m_portal);

  free(m_sessionRestoreToken);
}

gboolean PortalRemoteDesktop::timeoutHandler() const
{
  return true; // keep re-triggering
}

void PortalRemoteDesktop::reconnect(unsigned int timeout)
{
  auto initCallback = [](gpointer data) { return static_cast<PortalRemoteDesktop *>(data)->initSession(); };

  if (timeout > 0)
    g_timeout_add(timeout, initCallback, this);
  else
    g_idle_add(initCallback, this);
}

void PortalRemoteDesktop::requestReconnect()
{
  bool expected = false;
  if (!m_reconnectPending.compare_exchange_strong(expected, true)) {
    return;
  }
  LOG_WARN("requesting portal remote desktop session reconnect");
  g_idle_add(
      [](gpointer data) -> gboolean {
        static_cast<PortalRemoteDesktop *>(data)->teardownAndReconnect();
        return G_SOURCE_REMOVE;
      },
      this
  );
}

void PortalRemoteDesktop::cancelClipboardRetry() const
{
  if (m_clipboardRetrySourceId) {
    g_source_remove(m_clipboardRetrySourceId);
    m_clipboardRetrySourceId = 0;
  }
  if (m_pendingRetryMimes) {
    g_strfreev(m_pendingRetryMimes);
    m_pendingRetryMimes = nullptr;
  }
}

void PortalRemoteDesktop::cancelClaimRetry() const
{
  if (m_claimRetrySourceId) {
    g_source_remove(m_claimRetrySourceId);
    m_claimRetrySourceId = 0;
  }
}

void PortalRemoteDesktop::teardownAndReconnect()
{
  cancelClipboardRetry();
  cancelClaimRetry();
  if (m_session) {
    if (m_sessionSignalId) {
      g_signal_handler_disconnect(m_session, m_sessionSignalId);
      m_sessionSignalId = 0;
    }
    if (m_selectionTransferSignalId) {
      g_signal_handler_disconnect(m_session, m_selectionTransferSignalId);
      m_selectionTransferSignalId = 0;
    }
    if (m_selectionOwnerChangedSignalId) {
      g_signal_handler_disconnect(m_session, m_selectionOwnerChangedSignalId);
      m_selectionOwnerChangedSignalId = 0;
    }
    xdp_session_close(m_session);
    g_clear_object(&m_session);
  }
  m_events->addEvent(Event(EventTypes::EISessionClosed, m_computer->getEventTarget()));
  reconnect(1000);
}

void PortalRemoteDesktop::handleSessionClosed(XdpSession *session)
{
  LOG_ERR("portal remote desktop session was closed, reconnecting");
  cancelClipboardRetry();
  if (m_sessionSignalId) {
    g_signal_handler_disconnect(session, m_sessionSignalId);
    m_sessionSignalId = 0;
  }
  if (m_selectionTransferSignalId) {
    g_signal_handler_disconnect(session, m_selectionTransferSignalId);
    m_selectionTransferSignalId = 0;
  }
  if (m_selectionOwnerChangedSignalId) {
    g_signal_handler_disconnect(session, m_selectionOwnerChangedSignalId);
    m_selectionOwnerChangedSignalId = 0;
  }
  m_events->addEvent(Event(EventTypes::EISessionClosed, m_computer->getEventTarget()));

  // gcc warning "Suspicious usage of 'sizeof(A*)'" can be ignored
  g_clear_object(&m_session);

  reconnect(1000);
}

void PortalRemoteDesktop::handleSessionStarted(GObject *object, GAsyncResult *res)
{
  g_autoptr(GError) error = nullptr;
  auto session = XDP_SESSION(object);
  if (!xdp_session_start_finish(session, res, &error)) {
    if (m_sessionIteration > 1) {
      LOG_WARN("failed to restart portal remote desktop session, retrying: %s", error ? error->message : "unknown");
      teardownAndReconnect();
      return;
    }
    LOG_ERR("failed to start portal remote desktop session, quitting: %s", error ? error->message : "unknown");
    g_main_loop_quit(m_glibMainLoop);
    m_events->addEvent(Event(EventTypes::Quit));
    return;
  }

#ifdef HAVE_LIBPORTAL_CLIPBOARD
  if (!xdp_session_is_clipboard_enabled(session)) {
    if (Settings::value(Settings::Client::XdpClipboardRetried).toBool()) {
      // some backends never report clipboard enabled even when granted; don't loop forever
      LOG_DEBUG("clipboard still not enabled on remote desktop session after one retry, continuing without it");
    } else {
      LOG_WARN("clipboard not enabled on remote desktop session, discarding restore token to force a fresh session");
      Settings::setValue(Settings::Client::XdpRestoreToken, QString());
      Settings::setValue(Settings::Client::XdpClipboardRetried, true);
      free(m_sessionRestoreToken);
      m_sessionRestoreToken = nullptr;
      if (m_selectionTransferSignalId) {
        g_signal_handler_disconnect(session, m_selectionTransferSignalId);
        m_selectionTransferSignalId = 0;
      }
      if (m_selectionOwnerChangedSignalId) {
        g_signal_handler_disconnect(session, m_selectionOwnerChangedSignalId);
        m_selectionOwnerChangedSignalId = 0;
      }
      if (m_sessionSignalId) {
        g_signal_handler_disconnect(session, m_sessionSignalId);
        m_sessionSignalId = 0;
      }
      g_clear_object(&m_session);
      reconnect(0);
      return;
    }
  }
#endif

  free(m_sessionRestoreToken);
  m_sessionRestoreToken = xdp_session_get_restore_token(session);
  if (m_sessionRestoreToken) {
    Settings::setValue(Settings::Client::XdpRestoreToken, QString(m_sessionRestoreToken));
  }

  // ConnectToEIS requires version 2 of the xdg-desktop-portal (and the same
  // version in the impl.portal), i.e. you'll need an updated compositor on
  // top of everything...
  auto fd = -1;
  fd = xdp_session_connect_to_eis(session, &error);
  if (fd < 0) {
    if (m_sessionIteration > 1) {
      LOG_WARN("failed to connect to EIS on portal reconnect, retrying");
      teardownAndReconnect();
      return;
    }
    g_main_loop_quit(m_glibMainLoop);
    m_events->addEvent(Event(EventTypes::Quit));
    return;
  }

  // Socket ownership is transferred to the EiComputer
  m_events->addEvent(Event(EventTypes::EIConnected, m_computer->getEventTarget(), EiComputer::EiConnectInfo::alloc(fd))
  );

  if (m_claimPending.load()) {
    m_claimRetryCount = 0;
    performClaimClipboard();
  }
}

void PortalRemoteDesktop::handleInitSession(GObject *object, GAsyncResult *res)
{
  LOG_DEBUG("portal remote desktop session initialized");
  g_autoptr(GError) error = nullptr;

  auto session = xdp_portal_create_remote_desktop_session_finish(XDP_PORTAL(object), res, &error);
  if (!session) {
    LOG_ERR("failed to initialize remote desktop session: %s", error->message);
    // This was the first attempt to connect to the RD portal - quit if that
    // fails.
    if (m_sessionIteration == 0) {
      g_main_loop_quit(m_glibMainLoop);
      m_events->addEvent(Event(EventTypes::Quit));
    } else {
      this->reconnect(1000);
    }
    return;
  }

  m_session = session;
  ++m_sessionIteration;

  // FIXME: the lambda trick doesn't work here for unknown reasons, we need
  // the static function
  m_sessionSignalId = g_signal_connect(G_OBJECT(session), "closed", G_CALLBACK(handleSessionClosedCallback), this);

#ifdef HAVE_LIBPORTAL_CLIPBOARD
  xdp_session_request_clipboard(session);
  m_selectionTransferSignalId =
      g_signal_connect(G_OBJECT(session), "selection-transfer", G_CALLBACK(selectionTransferCallback), this);
  m_selectionOwnerChangedSignalId =
      g_signal_connect(G_OBJECT(session), "selection-owner-changed", G_CALLBACK(selectionOwnerChangedCallback), this);
#endif

  LOG_DEBUG("portal remote desktop session starting");
  xdp_session_start(
      session,
      nullptr, // parent
      nullptr, // cancellable
      [](GObject *obj, GAsyncResult *res, gpointer data) {
        static_cast<PortalRemoteDesktop *>(data)->handleSessionStarted(obj, res);
      },
      this
  );
}

gboolean PortalRemoteDesktop::initSession()
{
  m_reconnectPending.store(false);
  if (auto sessionToken = Settings::value(Settings::Client::XdpRestoreToken).toByteArray(); !sessionToken.isEmpty()) {
    free(m_sessionRestoreToken);
    m_sessionRestoreToken = strdup(sessionToken.data());
  }

  LOG_DEBUG("setting up remote desktop session with restore token %s", m_sessionRestoreToken);
  xdp_portal_create_remote_desktop_session_full(
      m_portal, static_cast<XdpDeviceType>(XDP_DEVICE_POINTER | XDP_DEVICE_KEYBOARD), XDP_OUTPUT_NONE,
      XDP_REMOTE_DESKTOP_FLAG_NONE, XDP_CURSOR_MODE_HIDDEN, XDP_PERSIST_MODE_PERSISTENT, m_sessionRestoreToken,
      nullptr, // cancellable
      [](GObject *obj, GAsyncResult *res, gpointer data) {
        static_cast<PortalRemoteDesktop *>(data)->handleInitSession(obj, res);
      },
      this
  );

  return false; // don't reschedule
}

void PortalRemoteDesktop::glibThread(const void *)
{
  auto context = g_main_loop_get_context(m_glibMainLoop);

  while (g_main_loop_is_running(m_glibMainLoop)) {
    Thread::testCancel();
    g_main_context_iteration(context, true);
  }
}

void PortalRemoteDesktop::claimClipboard() const
{
#ifdef HAVE_LIBPORTAL_CLIPBOARD
  // Dispatch off the Deskflow/EI input thread onto the GLib thread that owns m_session.
  m_claimPending.store(true);
  bool expected = false;
  if (m_claimIdleQueued.compare_exchange_strong(expected, true)) {
    g_idle_add(
        [](gpointer data) -> gboolean {
          auto *self = static_cast<const PortalRemoteDesktop *>(data);
          self->m_claimIdleQueued.store(false);
          if (self->m_claimPending.load()) {
            self->m_claimRetryCount = 0;
            self->performClaimClipboard();
          }
          return G_SOURCE_REMOVE;
        },
        const_cast<PortalRemoteDesktop *>(this)
    );
  }
#endif
}

void PortalRemoteDesktop::performClaimClipboard() const
{
#ifdef HAVE_LIBPORTAL_CLIPBOARD
  cancelClaimRetry();
  if (!m_session || !xdp_session_is_clipboard_enabled(m_session)) {
    LOG_DEBUG(
        "portal remote desktop clipboard claim deferred (%s), scheduling retry (%d/10)",
        !m_session ? "no session yet" : "clipboard not enabled yet", m_claimRetryCount + 1
    );
    if (m_claimRetryCount < 10) {
      ++m_claimRetryCount;
      m_claimRetrySourceId = g_timeout_add(
          250,
          [](gpointer data) -> gboolean {
            auto *self = static_cast<const PortalRemoteDesktop *>(data);
            self->m_claimRetrySourceId = 0;
            if (self->m_claimPending.load()) {
              self->performClaimClipboard();
            }
            return G_SOURCE_REMOVE;
          },
          const_cast<PortalRemoteDesktop *>(this)
      );
    }
    return;
  }
  m_claimPending.store(false);
  m_claimRetryCount = 0;
  PortalClipboard::claimOwnership(m_computer->getClipboardCache(), m_session);
#endif
}

void PortalRemoteDesktop::handleSelectionTransfer(XdpSession *session, const char *mimeType, uint32_t serial) const
{
#ifdef HAVE_LIBPORTAL_CLIPBOARD
  PortalClipboard::serveSelectionTransfer(m_computer->getClipboardCache(), session, mimeType, serial);
#else
  (void)session;
  (void)mimeType;
  (void)serial;
#endif
}

void PortalRemoteDesktop::handleSelectionOwnerChanged(XdpSession *session, char **mimeTypes, gboolean isOwner) const
{
#ifdef HAVE_LIBPORTAL_CLIPBOARD
  cancelClipboardRetry();
  if (isOwner) {
    LOG_DEBUG("portal remote desktop selection owner changed, we own it, ignoring");
    return;
  }

  const qint64 maxBytes = static_cast<qint64>(m_computer->maximumClipboardSize()) * 1024;
  if (PortalClipboard::readSelectionIntoCache(m_computer->getClipboardCache(), session, mimeTypes, maxBytes)) {
    m_computer->sendClipboardEvent(EventTypes::ClipboardGrabbed, kClipboardClipboard);
  } else if (mimeTypes && mimeTypes[0] && PortalClipboard::pickSupportedMime(mimeTypes)) {
    // Some Wayland/Electron apps announce selection ownership before their data pipe is ready;
    // retry once after 80ms without blocking the GLib main loop.
    m_pendingRetryMimes = g_strdupv(mimeTypes);
    m_clipboardRetrySourceId = g_timeout_add(
        80,
        [](gpointer data) -> gboolean {
          auto *self = static_cast<const PortalRemoteDesktop *>(data);
          self->m_clipboardRetrySourceId = 0;
          char **mimes = self->m_pendingRetryMimes;
          self->m_pendingRetryMimes = nullptr;
          if (self->m_session && mimes && !xdp_session_is_selection_owned_by_session(self->m_session)) {
            const qint64 retryMaxBytes = static_cast<qint64>(self->m_computer->maximumClipboardSize()) * 1024;
            if (PortalClipboard::readSelectionIntoCache(
                    self->m_computer->getClipboardCache(), self->m_session, mimes, retryMaxBytes
                )) {
              LOG_DEBUG("portal clipboard retry succeeded after 80ms");
              self->m_computer->sendClipboardEvent(EventTypes::ClipboardGrabbed, kClipboardClipboard);
            }
          }
          g_strfreev(mimes);
          return G_SOURCE_REMOVE;
        },
        const_cast<PortalRemoteDesktop *>(this)
    );
  }
#else
  (void)session;
  (void)mimeTypes;
  (void)isOwner;
#endif
}

} // namespace deskflow
