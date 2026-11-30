//! Linux's primary selection on the OS. On Wayland it goes through the primary selection
//! protocol on the windows' display connection (`platform::wayland_drop::set_primary`), as other
//! toolkits do; with no Wayland window up, or a compositor without the protocol, and on X11
//! (`PRIMARY`), through its own worker over arboard, beside the clipboard's, so a primary read
//! never waits behind a clipboard read and a secret's hold never sees it. What goes on it and
//! where a middle click pastes it is the runtime's (`runtime/input/primary_selection.rs`).
use arboard::{GetExtLinux, LinuxClipboardKind, SetExtLinux};

use super::*;
use crate::platform::wayland_drop::{self, Pasted};

enum Request {
    Write(String),
    Read(Pasted),
}

static WORKER: OnceLock<mpsc::Sender<Request>> = OnceLock::new();

fn worker() -> &'static mpsc::Sender<Request> {
    if cfg!(test) {
        panic!("unit test reached the OS primary selection; install a test clipboard (`rt.use_clipboard` or `Client::use_memory`)");
    }
    WORKER.get_or_init(|| {
        let (sender, requests) = mpsc::channel();
        std::thread::Builder::new().name("rune-primary".into()).spawn(move || run(requests)).ok();
        sender
    })
}

fn run(requests: mpsc::Receiver<Request>) {
    let mut board: Option<arboard::Clipboard> = None;
    for request in requests {
        if board.is_none() { board = arboard::Clipboard::new().ok(); }
        let Some(cb) = board.as_mut() else { continue };
        match request {
            Request::Write(text) => { cb.set().clipboard(LinuxClipboardKind::Primary).text(text).ok(); }
            Request::Read(done) => done(cb.get().clipboard(LinuxClipboardKind::Primary).text().ok()),
        }
    }
}

impl Client {
    /// Hands the OS what the runtime asked of the primary selection.
    pub(super) fn flush_primary(&self, rt: &mut crate::runtime::RuntimeCore) {
        let write = rt.edit.primary.write.take();
        let paste = rt.edit.primary.paste.take();
        if write.is_none() && paste.is_none() { return; }
        let wayland = wayland_drop::primary_available();
        if let Some(text) = write {
            if wayland { wayland_drop::set_primary(text); } else { worker().send(Request::Write(text)).ok(); }
        }
        let Some(target) = paste else { return };
        // The answer comes back as field `target`'s paste.
        let (reply, wake) = (self.sender.clone(), self.wake.clone());
        let done: Pasted = Box::new(move |text| {
            let text = text.filter(|t| !t.is_empty()).map(|t| ClipboardContent::from(Zeroizing::new(t)));
            if let Some(answer) = Purpose::Paste(Some(target), Forms::Text).reply(text) && reply.send(answer).is_ok() { wake(); }
        });
        if wayland { wayland_drop::paste_primary(done); } else { worker().send(Request::Read(done)).ok(); }
    }
}
