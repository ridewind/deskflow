/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2015 - 2021 Synergy App Ltd
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#include "base/Log.h"
#include "deskflow/KeyboardLayoutManager.h"
#include "deskflow/ProtocolUtil.h"

#include "ClientProxy1_8.h"
#include "server/Server.h"

#include <cstring>

ClientProxy1_8::ClientProxy1_8(
    const std::string &name, deskflow::IStream *adoptedStream, Server *server, IEventQueue *events
)
    : ClientProxy1_7(name, adoptedStream, server, events)
{
  synchronizeLanguages();
}

void ClientProxy1_8::synchronizeLanguages() const
{
  deskflow::KeyboardLayoutManager layoutManager;
  auto localLayouts = layoutManager.getSerializedLocalLayouts();
  if (!localLayouts.empty()) {
    LOG_VERBOSE("send server languages to the client: %s", localLayouts.c_str());
    ProtocolUtil::writef(getStream(), kMsgDLanguageSynchronisation, &localLayouts);
  } else {
    LOG_ERR("failed to read server languages");
  }
}

void ClientProxy1_8::keyDown(KeyID key, KeyModifierMask mask, KeyButton button, const std::string &language)
{
  LOG_VERBOSE(
      "send key down to \"%s\" id=%d, mask=0x%04x, button=0x%04x, layout=%s", getName().c_str(), key, mask, button,
      language.c_str()
  );
  ProtocolUtil::writef(getStream(), kMsgDKeyDown, key, mask, button, &language);
}

void ClientProxy1_8::keyRepeat(
    KeyID key, KeyModifierMask mask, int32_t count, KeyButton button, const std::string &language
)
{
  LOG_VERBOSE(
      "send key repeat to \"%s\" id=%d, mask=0x%04x, count=%d, button=0x%04x, layout=%s", getName().c_str(), key, mask,
      count, button, language.c_str()
  );
  ProtocolUtil::writef(getStream(), kMsgDKeyRepeat, key, mask, count, button, &language);
}

void ClientProxy1_8::sendWindowTransfer(
    uint32_t transferId, uint32_t flags, int16_t entryX, int16_t entryY, const std::string &metadataJson
) const
{
  LOG_INFO(
      "send window transfer to \"%s\": id=%u flags=0x%x entry=(%d,%d) meta=%s", getName().c_str(), transferId,
      flags, entryX, entryY, metadataJson.c_str()
  );
  ProtocolUtil::writef(getStream(), kMsgDWindowTransfer, transferId, flags, entryX, entryY, &metadataJson);
}

bool ClientProxy1_8::parseMessage(const uint8_t *code)
{
  if (memcmp(code, kMsgDWindowAck, 4) == 0) {
    uint32_t transferId = 0;
    uint8_t status = 0;
    ProtocolUtil::readf(getStream(), kMsgDWindowAck + 4, &transferId, &status);
    LOG_INFO("recv window transfer ack from \"%s\": id=%u status=%u", getName().c_str(), transferId, status);
    return true;
  }
  if (memcmp(code, kMsgDWindowInput, 4) == 0) {
    uint32_t transferId = 0;
    std::string inputJson;
    ProtocolUtil::readf(getStream(), kMsgDWindowInput + 4, &transferId, &inputJson);
    if (m_server != nullptr) {
      m_server->handleWindowInput(transferId, inputJson);
    }
    return true;
  }
  return ClientProxy1_7::parseMessage(code);
}
