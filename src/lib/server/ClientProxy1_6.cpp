/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2015 - 2016 Synergy App Ltd
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "server/ClientProxy1_6.h"

#include "base/Log.h"
#include "deskflow/ClipboardChunk.h"
#include "deskflow/ProtocolUtil.h"
#include "deskflow/StreamChunker.h"
#include "io/IStream.h"
#include "server/Server.h"

//
// ClientProxy1_6
//

ClientProxy1_6::ClientProxy1_6(const std::string &name, deskflow::IStream *stream, Server *server, IEventQueue *events)
    : ClientProxy1_5(name, stream, server, events),
      m_events(events)
{
  m_events->addHandler(EventTypes::ClipboardSending, this, [this](const auto &e) {
    ClipboardChunk::send(getStream(), e.getDataObject());
    resetHeartbeatTimer();
  });
}

ClientProxy1_6::~ClientProxy1_6()
{
  stopClipboardDrainTimer();
  m_outboundClipboardQueue.clear();
  m_events->removeHandler(EventTypes::ClipboardSending, this);
}

void ClientProxy1_6::stopClipboardDrainTimer()
{
  if (m_clipboardDrainTimer != nullptr) {
    m_events->removeHandler(EventTypes::Timer, m_clipboardDrainTimer);
    m_events->deleteTimer(m_clipboardDrainTimer);
    m_clipboardDrainTimer = nullptr;
  }
}

void ClientProxy1_6::drainNextClipboardChunk()
{
  if (m_outboundClipboardQueue.empty()) {
    stopClipboardDrainTimer();
    return;
  }
  OutboundClipboardChunk chunk = std::move(m_outboundClipboardQueue.front());
  m_outboundClipboardQueue.pop_front();
  ProtocolUtil::writef(getStream(), kMsgDClipboard, chunk.id, chunk.sequence, chunk.mark, &chunk.data);
  resetHeartbeatTimer();
  if (m_outboundClipboardQueue.empty()) {
    stopClipboardDrainTimer();
  }
}

void ClientProxy1_6::setClipboard(ClipboardID id, const IClipboard *clipboard)
{
  // ignore if this clipboard is already clean
  if (m_clipboard[id].m_dirty) {
    // this clipboard is now clean
    m_clipboard[id].m_dirty = false;
    Clipboard::copy(&m_clipboard[id].m_clipboard, clipboard);

    std::string data = m_clipboard[id].m_clipboard.marshall();

    const size_t size = data.size();
    LOG_DEBUG("sending clipboard %d to \"%s\" (size=%zu)", id, getName().c_str(), size);

    static constexpr size_t kPacedChunkSize = 64 * 1024;
    if (size <= kPacedChunkSize) {
      StreamChunker::sendClipboard(data, size, id, 0, m_events, this);
    } else {
      // Pace large clipboard transfers (64KB / 4ms) so pointer/enter/leave events interleave with <5ms latency.
      stopClipboardDrainTimer();
      m_outboundClipboardQueue.clear();
      m_outboundClipboardQueue.push_back(
          OutboundClipboardChunk{id, 0, ChunkType::DataStart, std::to_string(size)}
      );
      for (size_t offset = 0; offset < size; offset += kPacedChunkSize) {
        const size_t chunkLen = (size - offset) < kPacedChunkSize ? (size - offset) : kPacedChunkSize;
        m_outboundClipboardQueue.push_back(
            OutboundClipboardChunk{id, 0, ChunkType::DataChunk, data.substr(offset, chunkLen)}
        );
      }
      m_outboundClipboardQueue.push_back(OutboundClipboardChunk{id, 0, ChunkType::DataEnd, {}});
      drainNextClipboardChunk();
      if (!m_outboundClipboardQueue.empty()) {
        m_clipboardDrainTimer = m_events->newTimer(0.004, nullptr);
        m_events->addHandler(EventTypes::Timer, m_clipboardDrainTimer, [this](const auto &) {
          drainNextClipboardChunk();
        });
      }
    }
  }
}

bool ClientProxy1_6::recvClipboard()
{
  // parse message
  ClipboardID id;
  uint32_t seq;

  auto r = ClipboardChunk::assemble(
      getStream(), m_clipboardDataCached, id, seq, m_clipboardChunkState, m_server->getMaximumClipboardSizeBytes()
  );

  if (r == TransferState::Started) {
    size_t size = ClipboardChunk::getExpectedSize(m_clipboardChunkState);
    LOG_DEBUG("receiving clipboard %d size=%zu", id, size);
  } else if (r == TransferState::Finished) {
    LOG(
        (CLOG_DEBUG "received client \"%s\" clipboard %d seqnum=%d, size=%zu", getName().c_str(), id, seq,
         m_clipboardDataCached.size())
    );
    // save clipboard
    m_clipboard[id].m_clipboard.unmarshall(m_clipboardDataCached, 0);
    m_clipboard[id].m_sequenceNumber = seq;
    m_clipboardDataCached.clear();
    m_clipboardDataCached.shrink_to_fit();

    // notify
    auto *info = new ClipboardInfo;
    info->m_id = id;
    info->m_sequenceNumber = seq;
    m_events->addEvent(Event(EventTypes::ClipboardChanged, getEventTarget(), info));
  } else if (r == TransferState::Error) {
    return false;
  }

  return true;
}
