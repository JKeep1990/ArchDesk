//! Host-side chat popup (the host has no session window): a compact themed
//! window near the tray with the same bubble view as the controller's docked
//! panel ([`crate::ui::chat`]). Messages live only as long as the session.

use std::cell::RefCell;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::strings::{S, tr};
use crate::ui::chat::{self, ChatMsg};

thread_local! {
    /// Popups of this thread (for [`ChatWin::take_sent`]).
    static POPUPS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

pub struct ChatWin {
    hwnd: HWND,
    pub unread: u32,
}

impl ChatWin {
    /// `title` is "Chat — <peer>"; the popup shows the peer in its header.
    pub fn new(_owner: HWND, title: &str) -> Option<ChatWin> {
        let peer = title
            .rsplit(" \u{2014} ")
            .next()
            .unwrap_or(title)
            .to_owned();
        let hwnd = chat::popup(&peer);
        if hwnd.is_null() {
            return None;
        }
        POPUPS.with(|p| p.borrow_mut().push(hwnd));
        Some(ChatWin { hwnd, unread: 0 })
    }

    pub fn visible(&self) -> bool {
        // SAFETY: our window.
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    /// User asked for the chat (tray menu): show and focus it.
    pub fn show(&mut self, on: bool) {
        if on {
            chat::show_popup(self.hwnd, true);
            self.unread = 0;
        } else {
            // SAFETY: our window.
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    /// A message arrived: appear without taking the focus; the badge pulses.
    pub fn reveal(&mut self) {
        chat::show_popup(self.hwnd, false);
    }

    /// Adds a message from `who` (our own lines are already in the view).
    pub fn append(&mut self, who: &str, text: &str) {
        if who == tr(S::You) {
            return;
        }
        let visible = self.visible();
        chat::with_view(self.hwnd, |h, v| {
            v.push(ChatMsg {
                mine: false,
                system: false,
                text: text.to_owned(),
                at_ms: chat::local_ms(),
            });
            h.invalidate();
        });
        chat::notify_popup(self.hwnd);
        if !visible {
            self.unread += 1;
        }
    }

    /// The peer is typing.
    pub fn peer_typing(&self) {
        chat::with_view(self.hwnd, |h, v| v.on_peer_typing(h));
    }

    /// The local user typed in a popup of this thread since the last call.
    pub fn take_typing() -> bool {
        POPUPS.with(|p| {
            // Every popup's flag is cleared (no short-circuit).
            let mut any = false;
            for h in p.borrow().iter() {
                any |=
                    chat::with_view(*h, |_, v| std::mem::take(&mut v.typing_out)).unwrap_or(false);
            }
            any
        })
    }

    /// Messages typed in this thread's popups since the last call.
    pub fn take_sent() -> Vec<String> {
        POPUPS.with(|p| {
            p.borrow()
                .iter()
                .flat_map(|h| {
                    chat::with_view(*h, |_, v| std::mem::take(&mut v.outbox)).unwrap_or_default()
                })
                .collect()
        })
    }
}

impl Drop for ChatWin {
    fn drop(&mut self) {
        POPUPS.with(|p| p.borrow_mut().retain(|h| *h != self.hwnd));
        chat::remember_popup(self.hwnd);
        // SAFETY: our window.
        unsafe { DestroyWindow(self.hwnd) };
    }
}
