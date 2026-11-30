//! The primary selection on the shared controller against `primary_fake`: real protocol objects
//! over a socket, real pipes.

use std::sync::{Mutex, mpsc};
use std::time::Duration;

use wayland_client::{Connection, Proxy};

use super::super::{CONTROLLERS, Controller};
use super::fake::{self, Command, Fake};
use super::{paste_primary, primary_available, set_primary};

const WAIT: Duration = Duration::from_secs(5);
const TEXT_MIMES: &str = "text/plain;charset=utf-8 UTF8_STRING text/plain TEXT STRING";

/// The test thread as the UI thread: a controller on a display connection to the fake.
struct Harness {
    key: usize,
    fake: Fake,
    _host: Connection,
}

impl Harness {
    fn new(primary: bool) -> Self {
        let (fake, stream) = fake::start(primary);
        let host = Connection::from_socket(stream).expect("a connection");
        let display = host.backend().display_ptr();
        let controller = Controller::new(display.cast()).expect("the controller starts");
        CONTROLLERS.with(|map| map.borrow_mut().insert(display as usize, controller));
        let harness = Self { key: display as usize, fake, _host: host };
        if primary {
            harness.until("the seat's pointer and primary selection device", |h| h.logged("pointer") == 1 && h.logged("device") == 1);
        }
        harness
    }

    /// What the window's wake does: the controller dispatches what its watch thread read.
    fn pump(&self) {
        CONTROLLERS.with(|map| map.borrow_mut().get_mut(&self.key).expect("the controller").pump());
    }

    fn until(&self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let start = crate::time::now();
        while !done(self) {
            assert!(start.elapsed() < WAIT, "{what}; the compositor saw {:?}", self.fake.log());
            self.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn answer<T>(&self, what: &str, rx: &mpsc::Receiver<T>) -> T {
        let mut answer = None;
        self.until(what, |_| {
            answer = rx.try_recv().ok();
            answer.is_some()
        });
        answer.expect("answered")
    }

    /// The text another app's paste of the client's selection gets.
    fn asked(&self, mime: &'static str) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.fake.send(Command::Ask(mime, tx));
        self.answer("another app's paste", &rx)
    }

    /// What a middle click in the client pastes.
    fn pasted(&self) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        paste_primary(Box::new(move |text| { let _ = tx.send(text); }));
        self.answer("the client's paste", &rx)
    }

    /// The pointer's button comes up with `serial`, and the client has seen it.
    fn release(&self, serial: u32) {
        self.fake.send(Command::Release(serial));
        self.until("the release", |_| CONTROLLERS.with(|map| {
            map.borrow().get(&self.key).is_some_and(|c| c.state.seats.values().any(|s| s.primary.serial == Some(serial)))
        }));
    }

    /// Waits for the client to hold an offer of `mimes` as the seat's selection.
    fn offered(&self, mimes: &[&str]) {
        self.until("the selection's offer", |_| CONTROLLERS.with(|map| {
            map.borrow().get(&self.key).is_some_and(|c| c.state.seats.values().any(|s| {
                let offered = s.primary.selection.as_ref().and_then(|o| o.data::<Mutex<Vec<String>>>());
                offered.is_some_and(|m| *m.lock().unwrap() == mimes)
            }))
        }));
    }

    /// Another app selects `text`, and the client has its offer.
    fn select(&self, text: &'static str, mimes: &'static [&'static str]) {
        self.fake.send(Command::Select { text, mimes });
        self.offered(mimes);
    }

    fn logged(&self, entry: &str) -> usize {
        self.fake.log().iter().filter(|e| *e == entry).count()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        CONTROLLERS.with(|map| map.borrow_mut().remove(&self.key));
    }
}

#[test]
fn a_selection_goes_on_the_primary_selection_with_the_releases_serial() {
    let h = Harness::new(true);
    assert!(primary_available());
    h.release(41);
    set_primary("selected in Files".to_owned());
    h.until("set_selection", |h| h.logged(&format!("set_selection 41 {TEXT_MIMES}")) == 1);
    assert_eq!(h.asked("UTF8_STRING").as_deref(), Some("selected in Files"));
    assert_eq!(h.asked("text/plain;charset=utf-8").as_deref(), Some("selected in Files"));
}

#[test]
fn a_new_selection_replaces_the_source_and_the_old_one_goes() {
    let h = Harness::new(true);
    h.release(7);
    set_primary("first".to_owned());
    h.release(8);
    set_primary("second".to_owned());
    h.until("both selections", |h| h.logged(&format!("set_selection 8 {TEXT_MIMES}")) == 1);
    h.until("the first source destroyed", |h| h.logged("source destroyed") == 1);
    assert_eq!(h.asked("text/plain").as_deref(), Some("second"));
}

#[test]
fn a_middle_click_pastes_another_apps_selection_in_the_best_text_form() {
    let h = Harness::new(true);
    h.select("selected in kitty", &["text/plain", "UTF8_STRING"]);
    assert_eq!(h.pasted().as_deref(), Some("selected in kitty"));
    assert_eq!(h.logged("receive UTF8_STRING"), 1);
    // The next selection's offer replaces this one's.
    h.select("again", &["text/plain;charset=utf-8"]);
    assert_eq!(h.pasted().as_deref(), Some("again"));
    h.until("the first offer destroyed", |h| h.logged("offer destroyed") >= 1);
}

#[test]
fn a_middle_click_pastes_the_apps_own_selection_back() {
    let h = Harness::new(true);
    h.release(3);
    set_primary("mine".to_owned());
    h.until("set_selection", |h| h.logged(&format!("set_selection 3 {TEXT_MIMES}")) == 1);
    h.offered(&TEXT_MIMES.split(' ').collect::<Vec<_>>());
    assert_eq!(h.pasted().as_deref(), Some("mine"));
}

#[test]
fn a_selection_without_text_or_no_selection_pastes_nothing() {
    let h = Harness::new(true);
    assert_eq!(h.pasted(), None);
    h.select("png bytes", &["image/png"]);
    assert_eq!(h.pasted(), None);
    assert_eq!(h.logged("receive image/png"), 0);
}

#[test]
fn before_any_pointer_input_nothing_is_set() {
    let h = Harness::new(true);
    set_primary("no serial yet".to_owned());
    h.release(9);
    set_primary("after a release".to_owned());
    // Requests arrive in order: the first selection, had it been set, came before this one.
    h.until("set_selection", |h| h.logged(&format!("set_selection 9 {TEXT_MIMES}")) == 1);
    assert_eq!(h.fake.log().iter().filter(|e| e.starts_with("set_selection")).count(), 1);
    assert_eq!(h.asked("text/plain").as_deref(), Some("after a release"));
}

#[test]
fn the_controller_going_destroys_the_device_and_manager() {
    let h = Harness::new(true);
    h.release(5);
    set_primary("bye".to_owned());
    h.until("set_selection", |h| h.logged(&format!("set_selection 5 {TEXT_MIMES}")) == 1);
    CONTROLLERS.with(|map| map.borrow_mut().remove(&h.key));
    let start = crate::time::now();
    while !(h.logged("device destroyed") == 1 && h.logged("manager destroyed") == 1 && h.logged("source destroyed") == 1) {
        assert!(start.elapsed() < WAIT, "teardown; the compositor saw {:?}", h.fake.log());
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn without_the_protocol_the_primary_selection_is_not_taken() {
    let _h = Harness::new(false);
    assert!(!primary_available());
}
