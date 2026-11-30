//! Linux's primary selection on Wayland through `zwp_primary_selection_device_manager_v1`, the
//! protocol GTK, Qt, Chromium and terminals use for it, on the shared controller's seats. What
//! Rune selects goes on it as a source set with the serial of this client's latest pointer enter
//! or button, and a middle click reads the offer the compositor last gave the seat. Compositors
//! hand that offer to the client under the pointer; data control, which arboard uses, is for
//! clipboard managers, and some compositors (Hyprland) never pass what it sets to other apps.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1};

use super::{CONTROLLERS, Controller, QueueState};
use crate::platform::wayland_drop::machine::ReadOutcome;
use crate::platform::wayland_drop::pipe::{CancelToken, make_pipe, read_fd_bounded};

/// The text forms, most preferred first: what a source offers and what a paste asks for.
const TEXT_MIMES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];
/// The most a paste reads.
const MAX_BYTES: usize = 16 << 20;
/// How long a paste waits for the selection's owner to write it all.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Hears a paste's text: `None` when the seat has no text selection or it couldn't be read.
pub(crate) type Pasted = Box<dyn FnOnce(Option<String>) + Send>;

/// One seat's primary selection, as this client sees it.
#[derive(Default)]
pub(super) struct Seat {
    device: Option<ZwpPrimarySelectionDeviceV1>,
    /// The serial of this client's latest pointer enter or button on the seat.
    pub(super) serial: Option<u32>,
    /// Offers announced and not yet named the selection.
    announced: Vec<ZwpPrimarySelectionOfferV1>,
    /// The seat's primary selection, offered to this client.
    selection: Option<ZwpPrimarySelectionOfferV1>,
    /// What this client put on it last.
    source: Option<ZwpPrimarySelectionSourceV1>,
}

impl Seat {
    pub(super) fn new(manager: Option<&ZwpPrimarySelectionDeviceManagerV1>, seat: &WlSeat, qh: &QueueHandle<QueueState>, name: u32) -> Self {
        Self { device: manager.map(|m| m.get_device(seat, qh, name)), ..Self::default() }
    }

    /// Takes `offer` as the selection, destroying the offers it replaces.
    fn select(&mut self, offer: Option<ZwpPrimarySelectionOfferV1>) {
        for announced in self.announced.drain(..) {
            if offer.as_ref() != Some(&announced) {
                announced.destroy();
            }
        }
        if let Some(old) = std::mem::replace(&mut self.selection, offer) {
            old.destroy();
        }
    }

    /// Destroys the seat's proxies, before its `wl_seat` goes.
    pub(super) fn destroy(&mut self) {
        self.select(None);
        if let Some(source) = self.source.take() {
            source.destroy();
        }
        if let Some(device) = self.device.take() {
            device.destroy();
        }
    }
}

/// Whether the primary selection goes through this protocol on this thread: a Wayland window
/// is open and the compositor has it.
pub(crate) fn primary_available() -> bool {
    CONTROLLERS.with(|map| map.borrow().values().any(|c| c.state.primary_manager.is_some()))
}

/// Puts `text` on the primary selection.
pub(crate) fn set_primary(text: String) {
    CONTROLLERS.with(|map| {
        if let Some(controller) = map.borrow_mut().values_mut().find(|c| c.state.primary_manager.is_some()) {
            controller.set_primary(text.into());
        }
    });
}

/// Reads the primary selection's text for `done`, on a worker thread.
pub(crate) fn paste_primary(done: Pasted) {
    CONTROLLERS.with(|map| match map.borrow_mut().values_mut().find(|c| c.state.primary_manager.is_some()) {
        Some(controller) => controller.paste_primary(done),
        None => done(None),
    });
}

impl Controller {
    fn set_primary(&mut self, text: Arc<str>) {
        // The button that ended the selection came in with the events winit just read.
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            return;
        }
        let qh = self.queue.handle();
        self.state.set_primary(&qh, text);
        self.flush_now();
    }

    fn paste_primary(&mut self, done: Pasted) {
        // A selection the compositor gave with the pointer's enter came in with the events
        // winit just read.
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            return done(None);
        }
        self.state.paste_primary(done);
        self.flush_now();
    }

    fn flush_now(&mut self) {
        if std::mem::take(&mut self.state.needs_flush) {
            // A failed flush means the connection is gone; the next pump notices.
            self.queue.flush().ok();
        }
    }
}

impl QueueState {
    fn set_primary(&mut self, qh: &QueueHandle<Self>, text: Arc<str>) {
        let Some(manager) = &self.primary_manager else { return };
        for seat in self.seats.values_mut() {
            let primary = &mut seat.primary;
            let (Some(device), Some(serial)) = (&primary.device, primary.serial) else { continue };
            let source = manager.create_source(qh, text.clone());
            for mime in TEXT_MIMES {
                source.offer(mime.to_owned());
            }
            device.set_selection(Some(&source), serial);
            // After the request that replaced it: the compositor cancels it, then sees it go.
            if let Some(old) = primary.source.replace(source) {
                old.destroy();
            }
            self.needs_flush = true;
        }
    }

    fn paste_primary(&mut self, done: Pasted) {
        let offered = self.seats.values().find_map(|seat| {
            let offer = seat.primary.selection.as_ref()?;
            let mimes = offer.data::<Mutex<Vec<String>>>()?.lock().unwrap_or_else(|e| e.into_inner());
            let mime = TEXT_MIMES.into_iter().find(|m| mimes.iter().any(|offered| offered == m))?;
            Some((offer, mime))
        });
        let Some((offer, mime)) = offered else { return done(None) };
        let (Some((read, write)), Some(cancel)) = (make_pipe(), CancelToken::new()) else { return done(None) };
        offer.receive(mime.to_owned(), write.as_fd());
        drop(write);
        self.needs_flush = true;
        // When this client owns the selection, the UI thread writes it after this returns. A
        // paste that can't spawn its reader hears nothing.
        std::thread::Builder::new().name("rune-primary-read".into()).spawn(move || {
            let text = match read_fd_bounded(read, &cancel, MAX_BYTES, READ_TIMEOUT) {
                Some(ReadOutcome::Bytes(bytes)) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                _ => None,
            };
            done(text);
        }).ok();
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, u32> for QueueState {
    fn event(state: &mut Self, _: &ZwpPrimarySelectionDeviceV1, event: zwp_primary_selection_device_v1::Event, seat: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let primary = state.seats.get_mut(seat).map(|s| &mut s.primary).filter(|_| !state.tearing_down);
        match (event, primary) {
            (zwp_primary_selection_device_v1::Event::DataOffer { offer }, Some(primary)) => primary.announced.push(offer),
            (zwp_primary_selection_device_v1::Event::DataOffer { offer }, None) => offer.destroy(),
            (zwp_primary_selection_device_v1::Event::Selection { id }, Some(primary)) => primary.select(id),
            (zwp_primary_selection_device_v1::Event::Selection { id: Some(offer) }, None) => offer.destroy(),
            _ => return,
        }
        state.needs_flush = true;
    }

    wayland_client::event_created_child!(QueueState, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, Mutex::new(Vec::<String>::new())),
    ]);
}

impl Dispatch<ZwpPrimarySelectionOfferV1, Mutex<Vec<String>>> for QueueState {
    fn event(_: &mut Self, _: &ZwpPrimarySelectionOfferV1, event: zwp_primary_selection_offer_v1::Event, mimes: &Mutex<Vec<String>>, _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            mimes.lock().unwrap_or_else(|e| e.into_inner()).push(mime_type);
        }
    }
}

impl Dispatch<ZwpPrimarySelectionSourceV1, Arc<str>> for QueueState {
    fn event(state: &mut Self, source: &ZwpPrimarySelectionSourceV1, event: zwp_primary_selection_source_v1::Event, text: &Arc<str>, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => send(text.clone(), fd),
            zwp_primary_selection_source_v1::Event::Cancelled => {
                for seat in state.seats.values_mut() {
                    if seat.primary.source.as_ref() == Some(source) {
                        seat.primary.source = None;
                    }
                }
                source.destroy();
                state.needs_flush = true;
            }
            _ => {}
        }
    }
}

/// Writes the text into the reader's pipe on a worker thread, so a slow or stalled reader never
/// blocks the UI thread. Every form offered is the same UTF-8 text.
fn send(text: Arc<str>, fd: OwnedFd) {
    std::thread::Builder::new().name("rune-primary-send".into()).spawn(move || {
        // The reader may close the pipe early.
        File::from(fd).write_all(text.as_bytes()).ok();
    }).ok();
}

delegate_noop!(QueueState: ZwpPrimarySelectionDeviceManagerV1);

#[cfg(test)]
#[path = "primary_fake.rs"]
mod fake;
#[cfg(test)]
#[path = "primary_tests.rs"]
mod tests;
