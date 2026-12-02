/*
 * Deskflow -- mouse and keyboard sharing utility
 * SPDX-FileCopyrightText: (C) 2025 Deskflow Developers
 * SPDX-FileCopyrightText: (C) 2012 - 2016 Synergy App Ltd
 * SPDX-FileCopyrightText: (C) 2003 Chris Schoeneman
 * SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-OpenSSL-Exception
 */

#pragma once

#include "deskflow/DragWindowInfo.h"
#include <vector>
#include "deskflow/KeyTypes.h"
#include "deskflow/MouseTypes.h"

//! Primary computer interface
/*!
This interface defines the methods common to all platform dependent
primary computer implementations.
*/
class IPrimaryComputer
{
public:
  virtual ~IPrimaryComputer() = default;
  //! Button event data
  class ButtonInfo
  {
  public:
    ButtonInfo(ButtonID button, KeyModifierMask mask) : m_button{button}, m_mask{mask}
    {
      // do nothing
    }
    static ButtonInfo *alloc(ButtonID, KeyModifierMask);
    static ButtonInfo *alloc(const ButtonInfo &);

    static bool equal(const ButtonInfo *, const ButtonInfo *);

  public:
    ButtonID m_button;
    KeyModifierMask m_mask;
  };
  //! Motion event data
  class MotionInfo
  {
  public:
    static MotionInfo *alloc(int32_t x, int32_t y);

  public:
    int32_t m_x;
    int32_t m_y;
  };
  //! Wheel motion event data
  class WheelInfo
  {
  public:
    static WheelInfo *alloc(int32_t xDelta, int32_t yDelta);

  public:
    int32_t m_xDelta;
    int32_t m_yDelta;
  };
  //! Hot key event data
  class HotKeyInfo
  {
  public:
    static HotKeyInfo *alloc(uint32_t id);

  public:
    uint32_t m_id;
  };

  class EiConnectInfo
  {
  public:
    static EiConnectInfo *alloc(int fd);

  public:
    int m_fd;
  };

  //! @name manipulators
  //@{

  //! Update configuration
  /*!
  This is called when the configuration has changed.  \c activeSides
  is a bitmask of DirectionMask indicating which sides of the
  primary computer are linked to clients.  Override to handle the
  possible change in jump zones.
  */
  virtual void reconfigure(uint32_t activeSides) = 0;

  /**
   * @brief activeSides
   * @return a bitmask of DirectionMask indicating which sides of the primary computer are linked to clients
   */
  virtual uint32_t activeSides() = 0;

  //! Warp cursor
  /*!
  Warp the cursor to the absolute coordinates \c x,y.  Also
  discard input events up to and including the warp before
  returning.
  */
  virtual void warpCursor(int32_t x, int32_t y) = 0;

  //! Register a system hotkey
  /*!
  Registers a system-wide hotkey.  The computer should arrange for an event
  to be delivered to itself when the hot key is pressed or released.  When
  that happens the computer should post a \c getHotKeyDownEvent() or
  \c getHotKeyUpEvent(), respectively.  The hot key is key \p key with
  exactly the modifiers \p mask.  Returns 0 on failure otherwise an id
  that can be used to unregister the hotkey.

  A hot key is a set of modifiers and a key, which may itself be a modifier.
  The hot key is pressed when the hot key's modifiers and only those
  modifiers are logically down (active) and the key is pressed.  The hot
  key is released when the key is released, regardless of the modifiers.

  The hot key event should be generated no matter what window or application
  has the focus.  No other window or application should receive the key
  press or release events (they can and should see the modifier key events).
  When the key is a modifier, it's acceptable to allow the user to press
  the modifiers in any order or to require the user to press the given key
  last.
  */
  virtual uint32_t registerHotKey(KeyID key, KeyModifierMask mask) = 0;

  //! Unregister a system hotkey
  /*!
  Unregisters a previously registered hot key.
  */
  virtual void unregisterHotKey(uint32_t id) = 0;

  //! Prepare to synthesize input on primary computer
  /*!
  Prepares the primary computer to receive synthesized input.  We do not
  want to receive this synthesized input as user input so this method
  ensures that we ignore it.  Calls to \c fakeInputBegin() may not be
  nested.
  */
  virtual void fakeInputBegin() = 0;

  //! Done synthesizing input on primary computer
  /*!
  Undoes whatever \c fakeInputBegin() did.
  */
  virtual void fakeInputEnd() = 0;

  //@}
  //! @name accessors
  //@{

  //! Get jump zone size
  /*!
  Return the jump zone size, the size of the regions on the edges of
  the computer that cause the cursor to jump to another computer.
  */
  virtual int32_t getJumpZoneSize() const = 0;

  //! Test if mouse is pressed
  /*!
  Return true if any mouse button is currently pressed.  Ideally,
  "current" means up to the last processed event but it can mean
  the current physical mouse button state.
  */
  virtual bool isAnyMouseButtonDown(uint32_t &buttonID) const = 0;

  //! Get cursor center position
  /*!
  Return the cursor center position which is where we park the
  cursor to compute cursor motion deltas and should be far from
  the edges of the computer, typically the center.
  */
  virtual void getCursorCenter(int32_t &x, int32_t &y) const = 0;

  //! Get active dragged top-level window info (Windows primary only)
  virtual bool getActiveDragWindow(deskflow::DragWindowInfo &info) const
  {
    (void)info;
    return false;
  }

  //! Cancel an active local window move drag (Windows primary only)
  virtual bool cancelLocalWindowDrag(uint64_t hwnd)
  {
    (void)hwnd;
    return false;
  }

  //! Move a top-level window into the excluded virtual monitor (Windows primary only)
  virtual bool moveWindowToVirtualMonitor(
      uint64_t hwnd, int32_t &outX, int32_t &outY, int32_t &outW, int32_t &outH
  )
  {
    (void)hwnd;
    (void)outX;
    (void)outY;
    (void)outW;
    (void)outH;
    return false;
  }

  //! Restore a previously transferred window back to its original physical monitor rect
  virtual bool restoreWindowFromVirtualMonitor(uint64_t hwnd)
  {
    (void)hwnd;
    return false;
  }

  //! Find a newly opened visible top-level window sitting on the virtual monitor that is not yet tracked
  virtual bool findUntrackedVirtualMonitorWindow(
      const std::vector<uint64_t> &trackedHwnds, deskflow::DragWindowInfo &info
  ) const
  {
    (void)trackedHwnds;
    (void)info;
    return false;
  }

  //! Inject reverse mouse/keyboard input into a transferred window with anti-loop magic tag
  virtual bool injectWindowInput(uint64_t hwnd, int32_t winX, int32_t winY, const std::string &inputJson)
  {
    (void)hwnd;
    (void)winX;
    (void)winY;
    (void)inputJson;
    return false;
  }

  //@}
};
