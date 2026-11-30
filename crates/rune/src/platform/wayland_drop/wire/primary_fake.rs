//! A compositor for the primary selection's tests: a seat with a pointer, `wl_data_device_manager`
//! (the controller needs it) and, when asked, `zwp_primary_selection_device_manager_v1`, over a
//! socket pair on a thread. It keeps one primary selection as a compositor does: a client's
//! source or another app's text, offered to every device, a replaced source cancelled, and an
//! offer's `receive` passed to the source that owns it.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wayland_protocols::wp::primary_selection::zv1::server::zwp_primary_selection_device_manager_v1::{self, ZwpPrimarySelectionDeviceManagerV1};
use wayland_protocols::wp::primary_selection::zv1::server::zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1};
use wayland_protocols::wp::primary_selection::zv1::server::zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1};
use wayland_protocols::wp::primary_selection::zv1::server::zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::wl_data_device::{self, WlDataDevice};
use wayland_server::protocol::wl_data_device_manager::{self, WlDataDeviceManager};
use wayland_server::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource};

pub(super) enum Command {
    /// The pointer's left button comes up with this serial.
    Release(u32),
    /// Another app selects `text`, offered as these types.
    Select { text: &'static str, mimes: &'static [&'static str] },
    /// Another app pastes the client's selection as this type; its text comes back.
    Ask(&'static str, Sender<Option<String>>),
}

/// What the compositor saw, in order.
pub(super) type Log = Arc<Mutex<Vec<String>>>;

pub(super) struct Fake {
    tx: Option<Sender<Command>>,
    log: Log,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    pub(super) fn send(&self, command: Command) {
        self.tx.as_ref().expect("running").send(command).expect("the compositor runs");
    }

    pub(super) fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whose the primary selection is.
#[derive(Clone)]
enum Selection {
    Client(ZwpPrimarySelectionSourceV1),
    Other { text: &'static str, mimes: &'static [&'static str] },
}

struct Server {
    dh: DisplayHandle,
    log: Log,
    pointers: Vec<WlPointer>,
    devices: Vec<ZwpPrimarySelectionDeviceV1>,
    selection: Option<Selection>,
}

impl Server {
    fn note(&self, what: impl Into<String>) {
        self.log.lock().unwrap().push(what.into());
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Release(serial) => {
                for pointer in &self.pointers {
                    pointer.button(serial, 0, 0x110, ButtonState::Released);
                }
            }
            Command::Select { text, mimes } => self.select(Selection::Other { text, mimes }),
            Command::Ask(mime, reply) => {
                let Some(Selection::Client(source)) = &self.selection else {
                    let _ = reply.send(None);
                    return;
                };
                let (mut read, write) = std::io::pipe().expect("a pipe");
                source.send(mime.to_owned(), write.as_fd());
                drop(write);
                std::thread::spawn(move || {
                    let mut text = String::new();
                    let _ = reply.send(read.read_to_string(&mut text).ok().map(|_| text));
                });
            }
        }
    }

    /// Makes `selection` the primary selection, cancels the client's source it replaces, and
    /// offers it to every device.
    fn select(&mut self, selection: Selection) {
        if let Some(Selection::Client(old)) = self.selection.replace(selection.clone()) {
            old.cancelled();
        }
        let mimes = match &selection {
            Selection::Client(source) => source.data::<Mutex<Vec<String>>>().map(|m| m.lock().unwrap().clone()).unwrap_or_default(),
            Selection::Other { mimes, .. } => mimes.iter().map(|m| (*m).to_owned()).collect(),
        };
        for device in &self.devices {
            let Some(client) = device.client() else { continue };
            let Ok(offer) = client.create_resource::<ZwpPrimarySelectionOfferV1, Selection, Server>(&self.dh, device.version(), selection.clone()) else { continue };
            device.data_offer(&offer);
            for mime in &mimes {
                offer.offer(mime.clone());
            }
            device.selection(Some(&offer));
        }
    }
}

struct NoData;

impl ClientData for NoData {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

/// A compositor, with the primary selection protocol or without, and the client end of its socket.
pub(super) fn start(primary: bool) -> (Fake, UnixStream) {
    let (server_end, client_end) = UnixStream::pair().expect("a socket pair");
    let (tx, rx) = mpsc::channel();
    let log: Log = Arc::default();
    let thread_log = log.clone();
    let thread = std::thread::spawn(move || serve(primary, server_end, rx, thread_log));
    (Fake { tx: Some(tx), log, thread: Some(thread) }, client_end)
}

fn serve(primary: bool, stream: UnixStream, rx: Receiver<Command>, log: Log) {
    let mut display: Display<Server> = Display::new().expect("a display");
    let dh = display.handle();
    dh.create_global::<Server, WlSeat, ()>(5, ());
    dh.create_global::<Server, WlDataDeviceManager, ()>(3, ());
    if primary {
        dh.create_global::<Server, ZwpPrimarySelectionDeviceManagerV1, ()>(1, ());
    }
    let mut server = Server { dh: dh.clone(), log, pointers: Vec::new(), devices: Vec::new(), selection: None };
    display.handle().insert_client(stream, Arc::new(NoData)).expect("the client joins");
    loop {
        match rx.recv_timeout(Duration::from_millis(2)) {
            Ok(command) => server.command(command),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if display.dispatch_clients(&mut server).is_err() {
            return;
        }
        let _ = display.flush_clients();
    }
}

impl GlobalDispatch<WlSeat, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, resource: New<WlSeat>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(resource, ()).capabilities(wl_seat::Capability::Pointer);
    }
}

impl Dispatch<WlSeat, ()> for Server {
    fn request(state: &mut Self, _: &Client, _: &WlSeat, request: wl_seat::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_seat::Request::GetPointer { id } = request {
            state.pointers.push(init.init(id, ()));
            state.note("pointer");
        }
    }
}

impl Dispatch<WlPointer, ()> for Server {
    fn request(state: &mut Self, _: &Client, pointer: &WlPointer, request: wl_pointer::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_pointer::Request::Release = request {
            state.pointers.retain(|p| p != pointer);
        }
    }
}

impl GlobalDispatch<WlDataDeviceManager, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, resource: New<WlDataDeviceManager>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(resource, ());
    }
}

impl Dispatch<WlDataDeviceManager, ()> for Server {
    fn request(_: &mut Self, _: &Client, _: &WlDataDeviceManager, request: wl_data_device_manager::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_data_device_manager::Request::GetDataDevice { id, .. } = request {
            init.init(id, ());
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Server {
    fn request(_: &mut Self, _: &Client, _: &WlDataDevice, _: wl_data_device::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
}

impl GlobalDispatch<ZwpPrimarySelectionDeviceManagerV1, ()> for Server {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, resource: New<ZwpPrimarySelectionDeviceManagerV1>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceManagerV1, ()> for Server {
    fn request(state: &mut Self, _: &Client, _: &ZwpPrimarySelectionDeviceManagerV1, request: zwp_primary_selection_device_manager_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            zwp_primary_selection_device_manager_v1::Request::CreateSource { id } => {
                init.init(id, Mutex::new(Vec::<String>::new()));
            }
            zwp_primary_selection_device_manager_v1::Request::GetDevice { id, .. } => {
                state.devices.push(init.init(id, ()));
                state.note("device");
            }
            zwp_primary_selection_device_manager_v1::Request::Destroy => state.note("manager destroyed"),
            _ => {}
        }
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for Server {
    fn request(state: &mut Self, _: &Client, device: &ZwpPrimarySelectionDeviceV1, request: zwp_primary_selection_device_v1::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            zwp_primary_selection_device_v1::Request::SetSelection { source: Some(source), serial } => {
                let mimes = source.data::<Mutex<Vec<String>>>().map(|m| m.lock().unwrap().join(" ")).unwrap_or_default();
                state.note(format!("set_selection {serial} {mimes}"));
                state.select(Selection::Client(source));
            }
            zwp_primary_selection_device_v1::Request::Destroy => {
                state.devices.retain(|d| d != device);
                state.note("device destroyed");
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpPrimarySelectionSourceV1, Mutex<Vec<String>>> for Server {
    fn request(state: &mut Self, _: &Client, _: &ZwpPrimarySelectionSourceV1, request: zwp_primary_selection_source_v1::Request, mimes: &Mutex<Vec<String>>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            zwp_primary_selection_source_v1::Request::Offer { mime_type } => mimes.lock().unwrap().push(mime_type),
            zwp_primary_selection_source_v1::Request::Destroy => state.note("source destroyed"),
            _ => {}
        }
    }
}

impl Dispatch<ZwpPrimarySelectionOfferV1, Selection> for Server {
    fn request(state: &mut Self, _: &Client, _: &ZwpPrimarySelectionOfferV1, request: zwp_primary_selection_offer_v1::Request, selection: &Selection, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            zwp_primary_selection_offer_v1::Request::Receive { mime_type, fd } => {
                state.note(format!("receive {mime_type}"));
                match selection {
                    Selection::Client(source) if source.is_alive() => source.send(mime_type, fd.as_fd()),
                    Selection::Client(_) => {}
                    Selection::Other { text, .. } => {
                        let _ = File::from(fd).write_all(text.as_bytes());
                    }
                }
            }
            zwp_primary_selection_offer_v1::Request::Destroy => state.note("offer destroyed"),
            _ => {}
        }
    }
}
