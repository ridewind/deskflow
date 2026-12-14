/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2015 - 2016 Synergy App Ltd
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include "deskflow/ClipboardChunk.h"
#include "server/ClientProxy1_5.h"

#include <cstdint>
#include <deque>
#include <string>

class Server;
class IEventQueue;
class EventQueueTimer;

//! Proxy for client implementing protocol version 1.6
class ClientProxy1_6 : public ClientProxy1_5
{
public:
  ClientProxy1_6(const std::string &name, deskflow::IStream *adoptedStream, Server *server, IEventQueue *events);
  ~ClientProxy1_6() override;

  void setClipboard(ClipboardID id, const IClipboard *clipboard) override;
  bool recvClipboard() override;

private:
  struct OutboundClipboardChunk
  {
    ClipboardID id = 0;
    uint32_t sequence = 0;
    uint8_t mark = 0;
    std::string data;
  };
  void stopClipboardDrainTimer();
  void drainNextClipboardChunk();

  IEventQueue *m_events;
  std::string m_clipboardDataCached;
  ClipboardChunkAssemblyState m_clipboardChunkState;
  std::deque<OutboundClipboardChunk> m_outboundClipboardQueue;
  EventQueueTimer *m_clipboardDrainTimer = nullptr;
};
