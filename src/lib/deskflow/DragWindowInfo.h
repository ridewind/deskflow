/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2026 Deskflow Developers
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include <cstdint>
#include <string>

namespace deskflow {

//! Snapshot of a native top-level window currently being dragged on the primary computer
struct DragWindowInfo
{
  uint64_t hwnd = 0;
  std::string title;
  int32_t x = 0;
  int32_t y = 0;
  int32_t width = 0;
  int32_t height = 0;
  uint32_t dpi = 96;
};

} // namespace deskflow
