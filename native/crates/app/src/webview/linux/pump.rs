//! GTK's event pump on GPUI's loop (`pump_gtk`): GTK's events run as soon as one of GLib's poll fds is ready
//! (`Doorbell`: WebKit's IPC that brings a painted frame), a GLib timeout is due, or GPUI hands GTK something
//! (`nudge_pump`); at least every `pump_interval`. Before, the pump ran GTK every 8 ms whatever happened: 125 wakeups a
//! second on the main thread and the timer thread with every webview idle.

use std::cell::OnceCell;
use std::time::Duration;

use gpui::BackgroundExecutor;
use gtk::glib;
use gtk::glib::translate::ToGlibPtr;

thread_local! {
    /// Wakes the pump (`nudge_pump`), once its doorbell exists.
    static PUMP_NUDGE: OnceCell<futures::channel::mpsc::UnboundedSender<()>> = const { OnceCell::new() };
}

/// The pump's state between two runs of GTK's events: its doorbell, once made, and how long it waits next.
pub(super) struct Pump {
    doorbell: Option<Doorbell>,
    initialized: bool,
    /// How often GTK runs without a doorbell.
    interval: Duration,
    /// The last wait ended before its time (a ring, a nudge, a source ready).
    early: bool,
    wait: Duration,
    /// The doorbell polls GLib's fds for this wait.
    armed: bool,
}

impl Pump {
    /// A pump that runs GTK every `interval` until it has a doorbell.
    pub(super) fn new(interval: Duration) -> Self {
        Pump { doorbell: None, initialized: false, interval, early: false, wait: interval, armed: false }
    }

    /// After GTK's events ran (`dispatched` when GLib dispatched any): sets the next wait from GLib's fds and timeout
    /// and arms the doorbell with those fds, making the doorbell the first time.
    pub(super) fn ran(&mut self, context: &glib::MainContext, dispatched: bool) {
        if !self.initialized {
            self.initialized = true;
            self.doorbell = Doorbell::new().inspect_err(|error| eprintln!("[webview] GTK runs every {:?}, without a doorbell: {error}", self.interval)).ok();
            if let Some(doorbell) = &self.doorbell {
                PUMP_NUDGE.with(|nudge| nudge.set(doorbell.ring.clone()).ok());
            }
        }
        match self.doorbell.as_mut() {
            // An early run in which GLib dispatched nothing (an fd it keeps ready without a source to take it) waits for
            // the interval once, so such an fd cannot spin the pump.
            Some(doorbell) if !self.early || dispatched => {
                doorbell.drain();
                if let Some(poll) = glib_poll(context) {
                    if poll.dispatched {
                        self.wait = Duration::ZERO;
                    } else {
                        self.wait = poll.timeout.map_or(self.wait, |timeout| timeout.min(self.wait));
                        doorbell.arm(poll.fds);
                    }
                }
                self.armed = true;
            }
            Some(doorbell) => {
                doorbell.drain();
                self.wait = self.interval;
            }
            None => self.wait = self.interval,
        }
    }

    /// Waits until GTK's events should run again: the wait `ran` set, cut short by the doorbell when it is armed.
    pub(super) async fn wait(&mut self, executor: &BackgroundExecutor) {
        self.early = self.wait.is_zero();
        let timer = executor.timer(self.wait);
        let armed = std::mem::take(&mut self.armed);
        let rang = match self.doorbell.as_mut().filter(|_| armed) {
            Some(doorbell) => matches!(futures::future::select(futures::StreamExt::next(&mut doorbell.rings), timer).await, futures::future::Either::Left(_)),
            None => {
                timer.await;
                false
            }
        };
        self.early |= rang;
        self.wait = pump_interval(self.doorbell.is_some(), self.interval);
    }
}

/// Wakes `pump_gtk` now: GPUI handed GTK something (an event, a size, a script) whose sources GLib attached on this
/// thread, which rings no doorbell.
pub(super) fn nudge_pump() {
    PUMP_NUDGE.with(|nudge| {
        if let Some(nudge) = nudge.get() {
            let _ = nudge.unbounded_send(());
        }
    });
}

/// How long the pump waits at most: `IDLE_PUMP_INTERVAL` with a doorbell, whether or not GTK is busy, as GLib's fds
/// and timeouts and every GTK call from GPUI wake it on time; `interval` without one. The 8 ms interval also ran
/// while GTK had dispatched anything in the last half second, so a page that kept painting (a spinner) woke the main
/// thread 125 times a second on top of its frames, for sources that already ring or nudge.
fn pump_interval(doorbell: bool, interval: Duration) -> Duration {
    if doorbell { IDLE_PUMP_INTERVAL } else { interval }
}

/// The longest the pump waits with a doorbell: a bound for a source GLib attaches on this thread outside the pump (a
/// GTK call not behind `nudge_pump`), which rings no doorbell. Input and every other GTK call from GPUI nudge it, and
/// GLib's own fds and timeouts wake it on time.
const IDLE_PUMP_INTERVAL: Duration = Duration::from_millis(50);

/// GLib's poll fds and timeout for the pump's next wait, from the context's prepare, query and an unpolled check
/// (`g_main_context_iterate` waits on the same); `dispatched` when a source was ready and ran, so the pump runs again
/// at once to upload what it painted.
struct GlibPoll {
    fds: Vec<libc::pollfd>,
    timeout: Option<Duration>,
    dispatched: bool,
}

/// Checks every prepare at once with nothing polled, so GDK's Wayland source gives back the read intent its prepare took
/// (rscode#856, port/notes.md). GLib's check skips the sources below a ready one's priority, so ready sources run here
/// and the round repeats until a check finds none ready.
fn glib_poll(context: &glib::MainContext) -> Option<GlibPoll> {
    let _owner = context.acquire().ok()?;
    let raw: *mut glib::ffi::GMainContext = context.to_glib_none().0;
    let mut fds = vec![glib::ffi::GPollFD { fd: 0, events: 0, revents: 0 }; 16];
    let mut dispatched = false;
    loop {
        let mut priority = 0;
        // SAFETY: `raw` is `context`, which this thread owns (`acquire` above) while the guard lives; `priority` is a
        // live out-parameter. A source prepare finds ready is flagged, and the check below counts it.
        unsafe { glib::ffi::g_main_context_prepare(raw, &mut priority) };
        let mut timeout = -1;
        fds.resize(fds.capacity(), glib::ffi::GPollFD { fd: 0, events: 0, revents: 0 });
        loop {
            // SAFETY: as above; `fds` holds `fds.len()` entries GLib writes at most that many of, and returns how many
            // it has, more than that when they did not fit.
            let count = unsafe { glib::ffi::g_main_context_query(raw, priority, &mut timeout, fds.as_mut_ptr(), fds.len() as i32) }.max(0) as usize;
            if count <= fds.len() {
                fds.truncate(count);
                break;
            }
            fds.resize(count, glib::ffi::GPollFD { fd: 0, events: 0, revents: 0 });
        }
        // SAFETY: as above, `priority` is the one prepare gave, and `fds` holds the `fds.len()` entries query wrote.
        if unsafe { glib::ffi::g_main_context_check(raw, priority, fds.as_mut_ptr(), fds.len() as i32) } == glib::ffi::GFALSE {
            // GLib's G_IO_* condition bits are poll(2)'s on Linux.
            let fds = fds.iter().map(|fd| libc::pollfd { fd: fd.fd, events: fd.events as libc::c_short, revents: 0 }).collect();
            return Some(GlibPoll { fds, timeout: u64::try_from(timeout).ok().map(Duration::from_millis), dispatched });
        }
        // SAFETY: as above, after a check that found sources ready, as `g_main_context_iterate` dispatches them.
        unsafe { glib::ffi::g_main_context_dispatch(raw) };
        dispatched = true;
    }
}

/// Rings when one of the fds it was last armed with is ready, so the pump runs GTK's events as they arrive instead of at
/// its next interval. A thread polls the armed set and rings once per arm; each arm replaces the set.
struct Doorbell {
    /// What the thread rings; `nudge_pump` rings it too.
    ring: futures::channel::mpsc::UnboundedSender<()>,
    /// `None` once dropped, which tells the thread to leave.
    sets: Option<std::sync::mpsc::Sender<Vec<libc::pollfd>>>,
    /// An eventfd that makes the thread take the newest set.
    control: std::os::fd::OwnedFd,
    rings: futures::channel::mpsc::UnboundedReceiver<()>,
}

impl Doorbell {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: eventfd takes no pointers; a negative result is an error, read below.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor nothing else owns.
        let control = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let (sets, armed) = std::sync::mpsc::channel();
        let (ring, rings) = futures::channel::mpsc::unbounded();
        let thread_control = control.try_clone()?;
        let thread_ring = ring.clone();
        std::thread::Builder::new().name("gtk-doorbell".into()).spawn(move || ring_when_ready(&armed, &thread_control, &thread_ring))?;
        Ok(Self { ring, sets: Some(sets), control, rings })
    }

    /// Forgets the rings that came while the pump ran: it has run since.
    fn drain(&mut self) {
        while self.rings.try_recv().is_ok() {}
    }

    /// Has the thread poll `fds` in place of its set.
    fn arm(&mut self, fds: Vec<libc::pollfd>) {
        if self.sets.as_ref().is_some_and(|sets| sets.send(fds).is_ok()) {
            signal_eventfd(&self.control);
        }
    }
}

impl Drop for Doorbell {
    fn drop(&mut self) {
        // The thread leaves when the channel is gone and it next looks: wake it from its poll.
        self.sets = None;
        signal_eventfd(&self.control);
    }
}

fn signal_eventfd(fd: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    let one = 1u64.to_ne_bytes();
    // SAFETY: `one` is 8 live bytes, an eventfd's write unit; a full counter (EAGAIN) is still a signal.
    unsafe { libc::write(fd.as_raw_fd(), one.as_ptr().cast(), one.len()) };
}

/// The doorbell's thread: polls the newest armed set and the control eventfd; rings once when a polled fd is ready, then
/// waits for the next arm.
fn ring_when_ready(armed: &std::sync::mpsc::Receiver<Vec<libc::pollfd>>, control: &std::os::fd::OwnedFd, ring: &futures::channel::mpsc::UnboundedSender<()>) {
    use std::os::fd::AsRawFd;
    let Ok(mut fds) = armed.recv() else { return };
    loop {
        let mut polled = fds.clone();
        polled.push(libc::pollfd { fd: control.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        // SAFETY: `polled` is a live array of `polled.len()` pollfd entries.
        if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) } < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        let (set, own) = polled.split_at(fds.len());
        if own[0].revents != 0 {
            let mut count = [0u8; 8];
            // SAFETY: `count` is 8 live bytes, an eventfd's read unit; the fd is non-blocking.
            unsafe { libc::read(control.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
            match newest(armed, None) {
                Some(Some(newer)) => {
                    fds = newer;
                    continue;
                }
                Some(None) => {}
                None => return,
            }
        }
        if set.iter().any(|fd| fd.revents != 0) {
            if ring.unbounded_send(()).is_err() {
                return;
            }
            let Ok(next) = armed.recv() else { return };
            match newest(armed, Some(next)) {
                Some(Some(newer)) => fds = newer,
                _ => return,
            }
        }
    }
}

/// The newest set waiting in `armed`, from `first` on: `Some(None)` when none is, `None` when the pump is gone.
fn newest(armed: &std::sync::mpsc::Receiver<Vec<libc::pollfd>>, mut first: Option<Vec<libc::pollfd>>) -> Option<Option<Vec<libc::pollfd>>> {
    loop {
        match armed.try_recv() {
            Ok(set) => first = Some(set),
            Err(std::sync::mpsc::TryRecvError::Empty) => return Some(first),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Doorbell, IDLE_PUMP_INTERVAL};
    use gtk::glib;
    use gtk::glib::translate::ToGlibPtr;
    use std::os::fd::AsRawFd;

    /// A pipe whose read end the doorbell polls, and its write end.
    fn pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        // SAFETY: `fds` is room for the two descriptors pipe(2) writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are new and owned by nothing else.
        unsafe { (std::os::fd::OwnedFd::from_raw_fd(fds[0]), std::os::fd::OwnedFd::from_raw_fd(fds[1])) }
    }

    fn readable(fd: &std::os::fd::OwnedFd) -> Vec<libc::pollfd> {
        use std::os::fd::AsRawFd;
        vec![libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }]
    }

    fn write_byte(fd: &std::os::fd::OwnedFd) {
        use std::os::fd::AsRawFd;
        // SAFETY: one live byte.
        assert_eq!(unsafe { libc::write(fd.as_raw_fd(), [1u8].as_ptr().cast(), 1) }, 1);
    }

    /// Whether the doorbell rings within `within`.
    fn rings(doorbell: &mut Doorbell, within: std::time::Duration) -> bool {
        let until = std::time::Instant::now() + within;
        while std::time::Instant::now() < until {
            if doorbell.rings.try_recv().is_ok() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn the_pump_with_a_doorbell_waits_the_long_interval_even_while_gtk_is_busy() {
        let interval = std::time::Duration::from_millis(8);
        assert_eq!(super::pump_interval(true, interval), IDLE_PUMP_INTERVAL);
        assert_eq!(super::pump_interval(false, interval), interval);
    }

    #[test]
    fn the_doorbell_rings_once_when_an_armed_fd_is_ready() {
        let mut doorbell = Doorbell::new().unwrap();
        let (read, write) = pipe();
        doorbell.arm(readable(&read));
        assert!(!rings(&mut doorbell, std::time::Duration::from_millis(30)), "nothing is ready yet");
        write_byte(&write);
        assert!(rings(&mut doorbell, std::time::Duration::from_secs(2)));
        // The fd stays readable until GLib reads it; the doorbell waits for the next arm instead of ringing again.
        assert!(!rings(&mut doorbell, std::time::Duration::from_millis(30)));
        doorbell.arm(readable(&read));
        assert!(rings(&mut doorbell, std::time::Duration::from_secs(2)), "a new arm polls the set again");
    }

    #[test]
    fn an_arm_replaces_the_set_the_doorbell_polls() {
        let mut doorbell = Doorbell::new().unwrap();
        let (old_read, old_write) = pipe();
        let (new_read, new_write) = pipe();
        doorbell.arm(readable(&old_read));
        doorbell.arm(readable(&new_read));
        std::thread::sleep(std::time::Duration::from_millis(10));
        write_byte(&old_write);
        assert!(!rings(&mut doorbell, std::time::Duration::from_millis(30)), "the replaced set rings nothing");
        write_byte(&new_write);
        assert!(rings(&mut doorbell, std::time::Duration::from_secs(2)));
    }

    /// A GLib source that holds a read intent from its prepare to its check, as GDK's Wayland event source does on its
    /// display (gdk/wayland/gdkeventsource.c), polling a pipe's read end; `pending` makes its check find it ready.
    #[repr(C)]
    struct ReadIntent {
        source: glib::ffi::GSource,
        poll: glib::ffi::GPollFD,
        reading: bool,
        pending: bool,
        dispatched: u32,
    }

    static READ_INTENT: glib::ffi::GSourceFuncs = glib::ffi::GSourceFuncs {
        prepare: Some(read_intent_prepare),
        check: Some(read_intent_check),
        dispatch: Some(read_intent_dispatch),
        finalize: None,
        closure_callback: None,
        closure_marshal: None,
    };

    unsafe extern "C" fn read_intent_prepare(source: *mut glib::ffi::GSource, timeout: *mut std::ffi::c_int) -> glib::ffi::gboolean {
        // SAFETY: GLib passes the `ReadIntent` `read_intent` made, on the thread that owns its context, and a live
        // timeout out-parameter.
        unsafe {
            *timeout = -1;
            (*source.cast::<ReadIntent>()).reading = true;
        }
        glib::ffi::GFALSE
    }

    unsafe extern "C" fn read_intent_check(source: *mut glib::ffi::GSource) -> glib::ffi::gboolean {
        // SAFETY: as in `read_intent_prepare`.
        let source = unsafe { &mut *source.cast::<ReadIntent>() };
        source.reading = false;
        if source.pending { glib::ffi::GTRUE } else { glib::ffi::GFALSE }
    }

    unsafe extern "C" fn read_intent_dispatch(source: *mut glib::ffi::GSource, _: glib::ffi::GSourceFunc, _: glib::ffi::gpointer) -> glib::ffi::gboolean {
        // SAFETY: as in `read_intent_prepare`.
        let source = unsafe { &mut *source.cast::<ReadIntent>() };
        source.pending = false;
        source.dispatched += 1;
        glib::ffi::GTRUE
    }

    /// A `ReadIntent` on `context` at `priority`, polling `fd`; `drop_read_intent` destroys it.
    fn read_intent(context: &glib::MainContext, fd: &std::os::fd::OwnedFd, priority: i32) -> *mut ReadIntent {
        // SAFETY: `READ_INTENT` is static and GLib only reads it; the size is `ReadIntent`'s, which starts with its
        // `GSource`, and GLib zeroes the rest, a valid `ReadIntent`. The poll record lives in the source, which GLib
        // keeps alive while it is attached.
        unsafe {
            let source = glib::ffi::g_source_new(std::ptr::addr_of!(READ_INTENT).cast_mut(), std::mem::size_of::<ReadIntent>() as u32).cast::<ReadIntent>();
            (*source).poll = glib::ffi::GPollFD { fd: fd.as_raw_fd(), events: glib::ffi::G_IO_IN as u16, revents: 0 };
            glib::ffi::g_source_add_poll(source.cast(), std::ptr::addr_of_mut!((*source).poll));
            glib::ffi::g_source_set_priority(source.cast(), priority);
            glib::ffi::g_source_attach(source.cast(), context.to_glib_none().0);
            source
        }
    }

    fn drop_read_intent(source: *mut ReadIntent) {
        // SAFETY: `source` came from `read_intent`, which holds the reference given back here.
        unsafe {
            glib::ffi::g_source_destroy(source.cast());
            glib::ffi::g_source_unref(source.cast());
        }
    }

    #[test]
    fn the_pump_gives_back_the_read_intent_a_source_takes_in_prepare() {
        let context = glib::MainContext::new();
        let (read, _write) = pipe();
        let source = read_intent(&context, &read, glib::ffi::G_PRIORITY_DEFAULT);
        let poll = super::glib_poll(&context).unwrap();
        // SAFETY: `source` lives until `drop_read_intent`, and only this thread touches it.
        let reading = unsafe { (*source).reading };
        assert!(!reading, "the read intent outlived the pump's run, so GTK's next roundtrip waits for it forever (rscode#856)");
        assert!(!poll.dispatched);
        assert!(poll.fds.iter().any(|fd| fd.fd == read.as_raw_fd() && fd.events == libc::POLLIN), "the doorbell still polls the source's fd");
        drop_read_intent(source);
    }

    #[test]
    fn the_pump_runs_a_source_its_check_finds_ready_before_it_waits() {
        let context = glib::MainContext::new();
        let (read, _write) = pipe();
        let source = read_intent(&context, &read, glib::ffi::G_PRIORITY_DEFAULT);
        // SAFETY: as in the test above.
        unsafe { (*source).pending = true };
        assert!(super::glib_poll(&context).unwrap().dispatched, "the pump runs again at once to upload what it painted");
        // SAFETY: as in the test above.
        let (dispatched, reading) = unsafe { ((*source).dispatched, (*source).reading) };
        assert_eq!(dispatched, 1);
        assert!(!reading);
        drop_read_intent(source);
    }

    #[test]
    fn the_pump_gives_back_a_read_intent_behind_a_ready_source_of_higher_priority() {
        let context = glib::MainContext::new();
        let (read, _write) = pipe();
        let (urgent_read, _urgent_write) = pipe();
        let display = read_intent(&context, &read, glib::ffi::G_PRIORITY_DEFAULT);
        let urgent = read_intent(&context, &urgent_read, glib::ffi::G_PRIORITY_HIGH);
        // SAFETY: as in the tests above.
        unsafe { (*urgent).pending = true };
        assert!(super::glib_poll(&context).unwrap().dispatched);
        // GLib's check stops at the first priority below a ready source's: the round the urgent source is ready in skips
        // the display's check, and only the round after its dispatch gives the intent back.
        // SAFETY: as in the tests above.
        let reading = unsafe { (*display).reading };
        assert!(!reading, "a ready source of higher priority left the display's read intent held across the wait");
        // SAFETY: as in the tests above.
        let dispatched = unsafe { (*urgent).dispatched };
        assert_eq!(dispatched, 1);
        drop_read_intent(urgent);
        drop_read_intent(display);
    }
}
