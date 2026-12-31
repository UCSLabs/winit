//! Copy and paste through the seat's `wl_data_device`, the one winit also uses for drag and drop.
//!
//! A client should keep one data device per seat. Some compositors, Hyprland among them, send
//! the selection and drags to only one data device of a client, so a toolkit that binds a second
//! device for its clipboard stops receiving the selection once winit binds one for drops. Winit
//! therefore offers the clipboard on its own device.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tracing::warn;

use sctk::data_device_manager::data_device::DataDeviceData;
use sctk::data_device_manager::data_source::DataSourceData;
use sctk::data_device_manager::WritePipe;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_data_device_manager::WlDataDeviceManager;
use sctk::reexports::client::protocol::wl_data_source::WlDataSource;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use crate::platform_impl::wayland::state::WinitState;

/// The version of the data device protocol that has actions, and says when files are dropped.
const SAYS_DROPS_SINCE: u32 = 3;

/// The type of a list of files, one URI to a line (RFC 2483).
pub(super) const URI_LIST: &str = "text/uri-list";

/// `path` as a `file:` URI and the CRLF that ends its line in a `text/uri-list`.
fn uri_line(path: &std::path::Path) -> String {
    let mut line = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            line.push(char::from(byte));
        } else {
            line.push_str(&format!("%{byte:02X}"));
        }
    }
    line.push_str("\r\n");
    line
}

/// The text types winit offers, and accepts in this order of preference.
const TEXT_MIME_TYPES: [&str; 5] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];

/// How long a paste waits for the source to send all of its data before giving up.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// The most bytes read from another client's selection.
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;

/// Every live clipboard, so one can be found from the display handle a toolkit is given.
static CLIPBOARDS: Mutex<Vec<Weak<ClipboardState>>> = Mutex::new(Vec::new());

/// The clipboard of one event loop, shared between the loop and its users.
#[derive(Debug)]
pub struct ClipboardState {
    connection: Connection,
    queue_handle: QueueHandle<WinitState>,
    manager: Option<WlDataDeviceManager>,
    /// The `wl_display` pointer, to match a raw display handle.
    display: usize,
    /// A marker type offered with our own selection, so we recognise it when it comes back.
    marker: String,
    inner: Mutex<Inner>,
    /// The files of a drag we started, until it ends. (Locked after `inner`, never before.)
    dragging: Dragging,
}

#[derive(Debug, Default)]
struct Inner {
    seats: Vec<SeatClipboard>,
    /// The seat that last gave one of our windows input.
    active_seat: Option<ObjectId>,
    /// The selection we offer, until another client takes the selection.
    owned: Option<OwnedSelection>,
    /// The buttons held on our surfaces, which a drag can start from.
    presses: Presses,
}

#[derive(Debug)]
struct SeatClipboard {
    seat: ObjectId,
    device: WlDataDevice,
    /// The serial of the latest input event on this seat, which setting the selection needs.
    serial: Option<u32>,
}

/// A button held on one of our surfaces: a drag must name both, and a button's serial, not a
/// key's. (The tests have seats and surfaces of their own.)
#[derive(Debug)]
struct Press<Seat = ObjectId, Surface = WlSurface> {
    seat: Seat,
    surface: Surface,
    serial: u32,
    button: u32,
}

/// The buttons held on our surfaces, on any seat, the latest press last.
#[derive(Debug)]
struct Presses<Seat = ObjectId, Surface = WlSurface>(Vec<Press<Seat, Surface>>);

impl<Seat, Surface> Default for Presses<Seat, Surface> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<Seat: PartialEq, Surface> Presses<Seat, Surface> {
    fn note(&mut self, press: Press<Seat, Surface>) {
        self.release(&press.seat, press.button);
        self.0.push(press);
    }

    fn release(&mut self, seat: &Seat, button: u32) {
        self.0.retain(|press| &press.seat != seat || press.button != button);
    }

    /// Forgets a seat's presses: its pointer left, or the seat is gone.
    fn forget(&mut self, seat: &Seat) {
        self.0.retain(|press| &press.seat != seat);
    }

    /// The latest press on a surface that is still `alive`, for a drag to start from. The drag
    /// takes the pointer, so that seat's presses are used up.
    fn take_latest(&mut self, alive: impl Fn(&Surface) -> bool) -> Option<Press<Seat, Surface>> {
        self.0.retain(|press| alive(&press.surface));
        let latest = self.0.pop()?;
        self.forget(&latest.seat);
        Some(latest)
    }
}

/// The `text/uri-list` of a drag of files we started. (`S` is its source; the tests have one of
/// their own.)
#[derive(Debug)]
struct OwnedDrag<S = WlDataSource> {
    source: S,
    uris: Arc<str>,
    /// Whether the files were let go on a window. A cancel after that may only mean that the
    /// window never said it was done with them, so they count as dropped all the same.
    dropped: bool,
    ended: Ended,
}

impl<S> OwnedDrag<S> {
    /// A drag whose source has protocol `version`. An older compositor never says that the files
    /// were dropped: they count as dropped from the start, as they may still be read.
    fn new(source: S, version: u32, uris: Arc<str>, ended: Ended) -> Self {
        Self { source, uris, dropped: version < SAYS_DROPS_SINCE, ended }
    }

    /// Says how the drag ended. Not to be called with anything locked.
    fn tell(self) {
        (self.ended.0)(self.dropped);
    }
}

/// The drag we started, until it ends.
#[derive(Debug)]
struct Dragging<S = WlDataSource>(Mutex<Option<OwnedDrag<S>>>);

impl<S> Default for Dragging<S> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<S: PartialEq> Dragging<S> {
    /// The list of files, when `source` is our drag's.
    fn uris(&self, source: &S) -> Option<Arc<str>> {
        let drag = self.0.lock().unwrap();
        drag.as_ref().filter(|drag| &drag.source == source).map(|drag| drag.uris.clone())
    }

    /// Notes that the files were let go on a window, when `source` is our drag's.
    fn note_drop(&self, source: &S) {
        let mut drag = self.0.lock().unwrap();
        if let Some(drag) = drag.as_mut().filter(|drag| &drag.source == source) {
            drag.dropped = true;
        }
    }

    /// Our drag, when `source` is its, which is then forgotten.
    fn take(&self, source: &S) -> Option<OwnedDrag<S>> {
        let mut drag = self.0.lock().unwrap();
        if drag.as_ref().is_some_and(|drag| &drag.source == source) {
            drag.take()
        } else {
            None
        }
    }

    /// The drag is over, when `source` is its: says how it ended, once, with nothing locked.
    fn end(&self, source: &S) {
        if let Some(drag) = self.take(source) {
            drag.tell();
        }
    }
}

/// Told how the drag ended: whether the files were dropped.
struct Ended(Box<dyn FnOnce(bool) + Send>);

impl std::fmt::Debug for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ended")
    }
}

#[derive(Debug)]
struct OwnedSelection {
    source: WlDataSource,
    text: Arc<str>,
}

impl ClipboardState {
    pub fn new(
        connection: &Connection,
        queue_handle: &QueueHandle<WinitState>,
        manager: Option<WlDataDeviceManager>,
    ) -> Arc<Self> {
        let display = connection.display().id().as_ptr() as usize;
        let state = Arc::new(Self {
            connection: connection.clone(),
            queue_handle: queue_handle.clone(),
            manager,
            display,
            marker: format!(
                "application/x-winit-selection;pid={};display={display:x}",
                std::process::id()
            ),
            inner: Mutex::new(Inner::default()),
            dragging: Dragging::default(),
        });

        let mut clipboards = CLIPBOARDS.lock().unwrap();
        clipboards.retain(|clipboard| clipboard.strong_count() > 0);
        clipboards.push(Arc::downgrade(&state));
        state
    }

    /// The clipboard of the event loop connected through this `wl_display`.
    pub fn for_display(display: *mut std::ffi::c_void) -> Option<Arc<Self>> {
        let clipboards = CLIPBOARDS.lock().unwrap();
        clipboards
            .iter()
            .filter_map(Weak::upgrade)
            .find(|clipboard| clipboard.display == display as usize)
    }

    pub fn add_seat(&self, seat: ObjectId, device: WlDataDevice) {
        let mut inner = self.inner.lock().unwrap();
        inner.seats.retain(|entry| entry.seat != seat);
        inner.seats.push(SeatClipboard { seat, device, serial: None });
    }

    pub fn remove_seat(&self, seat: &ObjectId) {
        let mut inner = self.inner.lock().unwrap();
        inner.seats.retain(|entry| &entry.seat != seat);
        inner.presses.forget(seat);
        if inner.active_seat.as_ref() == Some(seat) {
            inner.active_seat = None;
        }
    }

    /// Records input on a seat: its serial, and that this seat is the one in use.
    pub fn note_input(&self, seat: &ObjectId, serial: u32) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.seats.iter_mut().find(|entry| &entry.seat == seat) {
            entry.serial = Some(serial);
            inner.active_seat = Some(seat.clone());
        }
    }

    /// The text of our own selection for a source the compositor asks to send.
    pub fn owned_text(&self, source: &WlDataSource) -> Option<Arc<str>> {
        let inner = self.inner.lock().unwrap();
        inner.owned.as_ref().filter(|owned| &owned.source == source).map(|owned| owned.text.clone())
    }

    /// Forgets our selection once another client has taken it.
    pub fn source_cancelled(&self, source: &WlDataSource) {
        let mut inner = self.inner.lock().unwrap();
        if inner.owned.as_ref().is_some_and(|owned| &owned.source == source) {
            inner.owned = None;
        }
        drop(inner);
        source.destroy();
        self.dragging.end(source);
    }

    /// Sends our selection's text through the pipe the compositor gave us.
    pub fn send(&self, source: &WlDataSource, mime_type: &str, pipe: WritePipe) {
        let text = match self.dragging.uris(source) {
            Some(uris) if mime_type == URI_LIST => uris,
            Some(_) => return,
            None => {
                let Some(text) = self.owned_text(source) else { return };
                if !TEXT_MIME_TYPES.contains(&mime_type) && mime_type != self.marker {
                    return;
                }
                text
            },
        };
        let mut file = File::from(OwnedFd::from(pipe));
        // The reader may be slow, or be this very process: write off the event loop.
        let spawned = std::thread::Builder::new().name("winit-clipboard".into()).spawn(move || {
            if let Err(error) = file.write_all(text.as_bytes()) {
                if error.kind() != ErrorKind::BrokenPipe {
                    warn!("Failed to send the clipboard: {error}");
                }
            }
        });
        if let Err(error) = spawned {
            warn!("Failed to send the clipboard: {error}");
        }
    }

    fn active_device(inner: &Inner) -> Option<&SeatClipboard> {
        inner
            .active_seat
            .as_ref()
            .and_then(|seat| inner.seats.iter().find(|entry| &entry.seat == seat))
            .or_else(|| inner.seats.first())
    }

    pub fn load_text(&self) -> io::Result<String> {
        let inner = self.inner.lock().unwrap();
        let offer = Self::active_device(&inner)
            .and_then(|entry| entry.device.data::<DataDeviceData>())
            .and_then(|data| data.selection_offer());

        let Some(offer) = offer else {
            // The compositor hasn't told us about a selection, but one we set is still ours.
            return match &inner.owned {
                Some(owned) => Ok(owned.text.to_string()),
                None => Err(io::Error::new(ErrorKind::NotFound, "the clipboard is empty")),
            };
        };

        let types = offer.with_mime_types(|types| types.to_vec());
        if types.iter().any(|mime| mime == &self.marker) {
            // Our own selection: reading it through the compositor would wait on this thread.
            if let Some(owned) = &inner.owned {
                return Ok(owned.text.to_string());
            }
        }

        let Some(mime) = TEXT_MIME_TYPES.iter().find(|mime| types.iter().any(|t| t == *mime))
        else {
            return Err(io::Error::new(ErrorKind::InvalidData, "the clipboard holds no text"));
        };

        let pipe = offer.receive(mime.to_string()).map_err(|error| match error {
            sctk::data_device_manager::data_offer::DataOfferError::Io(error) => error,
            other => io::Error::new(ErrorKind::Other, other.to_string()),
        })?;
        drop(inner);
        // The source only writes once the compositor has our request.
        self.connection.flush().map_err(|error| io::Error::new(ErrorKind::Other, error))?;

        let bytes = read_with_timeout(File::from(OwnedFd::from(pipe)), MAX_CLIPBOARD_BYTES)?;
        let text = String::from_utf8_lossy(&bytes);
        // `text/*` types use CRLF line endings, but applications expect LF.
        Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
    }

    /// The first of `mimes` (in the caller's order of preference) that the other client's
    /// selection offers, with its bytes, at most `max_bytes` of them. Our own selection is text
    /// alone, so it never answers here: the caller asks for text with `load_text`.
    pub fn load_mime(&self, mimes: &[&str], max_bytes: usize) -> io::Result<(String, Vec<u8>)> {
        let inner = self.inner.lock().unwrap();
        let offer = Self::active_device(&inner)
            .and_then(|entry| entry.device.data::<DataDeviceData>())
            .and_then(|data| data.selection_offer());
        let Some(offer) = offer else {
            return Err(io::Error::new(ErrorKind::NotFound, "the clipboard is empty"));
        };

        let types = offer.with_mime_types(|types| types.to_vec());
        if types.iter().any(|mime| mime == &self.marker) {
            return Err(io::Error::new(ErrorKind::NotFound, "the clipboard holds our own text"));
        }
        let Some(mime) = mimes.iter().find(|mime| types.iter().any(|t| t == **mime)) else {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "the clipboard holds none of those types",
            ));
        };

        let pipe = offer.receive((*mime).to_string()).map_err(|error| match error {
            sctk::data_device_manager::data_offer::DataOfferError::Io(error) => error,
            other => io::Error::new(ErrorKind::Other, other.to_string()),
        })?;
        drop(inner);
        self.connection.flush().map_err(|error| io::Error::new(ErrorKind::Other, error))?;

        let bytes =
            read_with_timeout(File::from(OwnedFd::from(pipe)), max_bytes.min(MAX_CLIPBOARD_BYTES))?;
        Ok(((*mime).to_string(), bytes))
    }

    /// Records a button press on one of our surfaces, which a drag can start from.
    pub fn note_press(&self, seat: ObjectId, surface: &WlSurface, serial: u32, button: u32) {
        let press = Press { seat, surface: surface.clone(), serial, button };
        self.inner.lock().unwrap().presses.note(press);
    }

    /// Records that a button was let go.
    pub fn note_release(&self, seat: &ObjectId, button: u32) {
        self.inner.lock().unwrap().presses.release(seat, button);
    }

    /// Records that a seat's pointer left our surface.
    pub fn note_leave(&self, seat: &ObjectId) {
        self.inner.lock().unwrap().presses.forget(seat);
    }

    /// Starts dragging `paths`, offered to the window under the pointer as a `text/uri-list` of
    /// files, from the surface that took the latest button press. The button must still be down,
    /// and one press starts one drag. `ended` is told whether they were dropped.
    pub fn start_file_drag(
        &self,
        paths: &[PathBuf],
        ended: Box<dyn FnOnce(bool) + Send>,
    ) -> io::Result<()> {
        let Some(manager) = &self.manager else {
            return Err(io::Error::new(ErrorKind::Unsupported, "no data device manager"));
        };
        if paths.is_empty() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "nothing to drag"));
        }
        if paths.iter().any(|path| !path.is_absolute()) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "a dragged file's path is relative",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(press) = inner.presses.take_latest(Proxy::is_alive) else {
            return Err(io::Error::new(ErrorKind::Other, "no button is down to start a drag for"));
        };
        let Some(entry) = inner.seats.iter().find(|entry| entry.seat == press.seat) else {
            return Err(io::Error::new(ErrorKind::NotFound, "no seat"));
        };

        let source = manager.create_data_source(&self.queue_handle, DataSourceData::default());
        source.offer(URI_LIST.to_owned());
        // An older compositor takes this request for a protocol error.
        if source.version() >= SAYS_DROPS_SINCE {
            source.set_actions(DndAction::Copy);
        }
        // Locked before the drag starts, so that its events find it.
        let mut dragging = self.dragging.0.lock().unwrap();
        entry.device.start_drag(Some(&source), &press.surface, None, press.serial);

        let uris: String = paths.iter().map(|path| uri_line(path)).collect();
        let drag = OwnedDrag::new(source.clone(), source.version(), uris.into(), Ended(ended));
        let previous = dragging.replace(drag);
        drop(dragging);
        drop(inner);
        if let Some(previous) = previous {
            previous.source.destroy();
            previous.tell();
        }
        // A full socket is not a failed drag: the request goes out with the next flush.
        match self.connection.flush() {
            Err(wayland_backend::client::WaylandError::Io(error))
                if error.kind() == ErrorKind::WouldBlock =>
            {
                Ok(())
            },
            Err(error) => {
                if self.dragging.take(&source).is_some() {
                    source.destroy();
                }
                Err(io::Error::new(ErrorKind::Other, error))
            },
            Ok(()) => Ok(()),
        }
    }

    /// Notes that the files of our drag were let go on a window, which may still read them.
    pub fn drag_dropped(&self, source: &WlDataSource) {
        self.dragging.note_drop(source);
    }

    /// Forgets the drag once the window it was dropped on is done with it.
    pub fn drag_finished(&self, source: &WlDataSource) {
        source.destroy();
        self.dragging.end(source);
    }

    /// Whether the other client's selection offers any of `mimes`. Nothing is requested from the
    /// source: only the types the compositor announced are looked at.
    pub fn offers(&self, mimes: &[&str]) -> bool {
        let inner = self.inner.lock().unwrap();
        let offer = Self::active_device(&inner)
            .and_then(|entry| entry.device.data::<DataDeviceData>())
            .and_then(|data| data.selection_offer());
        let Some(offer) = offer else { return false };
        let types = offer.with_mime_types(|types| types.to_vec());
        if types.iter().any(|mime| mime == &self.marker) {
            return false;
        }
        mimes.iter().any(|mime| types.iter().any(|t| t == *mime))
    }

    pub fn store_text(&self, text: String) -> io::Result<()> {
        let Some(manager) = &self.manager else {
            return Err(io::Error::new(ErrorKind::Unsupported, "no data device manager"));
        };
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = Self::active_device(&inner) else {
            return Err(io::Error::new(ErrorKind::NotFound, "no seat"));
        };
        let Some(serial) = entry.serial else {
            return Err(io::Error::new(ErrorKind::Other, "no input to set the clipboard for"));
        };

        let source = manager.create_data_source(&self.queue_handle, DataSourceData::default());
        for mime in TEXT_MIME_TYPES {
            source.offer(mime.to_owned());
        }
        source.offer(self.marker.clone());
        entry.device.set_selection(Some(&source), serial);

        if let Some(previous) = inner.owned.replace(OwnedSelection { source, text: text.into() }) {
            previous.source.destroy();
        }
        drop(inner);
        self.connection.flush().map_err(|error| io::Error::new(ErrorKind::Other, error))
    }
}

impl Drop for ClipboardState {
    fn drop(&mut self) {
        if let Some(owned) = self.inner.get_mut().unwrap().owned.take() {
            owned.source.destroy();
        }
        if let Some(drag) = self.dragging.0.get_mut().unwrap().take() {
            drag.source.destroy();
        }
    }
}

/// Reads a pipe to its end, giving up if it isn't all there within [`READ_TIMEOUT`] of the start.
fn read_with_timeout(file: File, max_bytes: usize) -> io::Result<Vec<u8>> {
    read_within(file, max_bytes, READ_TIMEOUT)
}

fn read_within(mut file: File, max_bytes: usize, limit: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + limit;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid descriptor owned by `file`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }

    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(read) => {
                if bytes.len().saturating_add(read) > max_bytes {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "the clipboard is too large",
                    ));
                }
                bytes.extend_from_slice(&chunk[..read]);
            },
            Err(error) if error.kind() == ErrorKind::Interrupted => {},
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "the clipboard's owner did not send it in time",
                    ));
                }
                let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let millis = left.as_millis().min(i32::MAX as u128).max(1) as i32;
                // SAFETY: `poll` points to one valid `pollfd`.
                let ready = unsafe { libc::poll(&mut poll, 1, millis) };
                if ready == 0 {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "the clipboard's owner did not send it",
                    ));
                }
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            },
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc;

    fn pipe_with(bytes: &[u8]) -> File {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are fresh and owned here.
        let (mut write, read) = unsafe {
            (
                <File as std::os::fd::FromRawFd>::from_raw_fd(fds[1]),
                <File as std::os::fd::FromRawFd>::from_raw_fd(fds[0]),
            )
        };
        write.write_all(bytes).unwrap();
        read
    }

    #[test]
    fn a_slow_trickle_still_ends_at_the_deadline() {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are fresh and owned here.
        let (mut write, read) = unsafe {
            (
                <File as std::os::fd::FromRawFd>::from_raw_fd(fds[1]),
                <File as std::os::fd::FromRawFd>::from_raw_fd(fds[0]),
            )
        };
        let writer = std::thread::spawn(move || {
            for _ in 0..40 {
                if write.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let start = Instant::now();
        let error = read_within(read, 1 << 20, Duration::from_millis(300)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(900));
        let _ = writer.join();
    }

    #[test]
    fn each_dragged_file_is_one_encoded_line() {
        let line = uri_line(std::path::Path::new("/tmp/Caf\u{e9} notes #1.txt"));
        assert_eq!(line, "file:///tmp/Caf%C3%A9%20notes%20%231.txt\r\n");
    }

    #[test]
    fn a_dragged_files_name_cannot_add_a_line() {
        let name = std::ffi::OsStr::from_bytes(b"/tmp/a\r\nfile:///etc/passwd\xff%");
        let line = uri_line(std::path::Path::new(name));
        assert_eq!(line, "file:///tmp/a%0D%0Afile%3A///etc/passwd%FF%25\r\n");
    }

    /// The buttons held after `events` (seat, button, whether it was pressed), each press on the
    /// surface and with the serial of its place in the list.
    fn held(events: &[(u32, u32, bool)]) -> Presses<u32, usize> {
        let mut presses = Presses::default();
        for (surface, &(seat, button, pressed)) in events.iter().enumerate() {
            if pressed {
                presses.note(Press { seat, surface, serial: surface as u32, button });
            } else {
                presses.release(&seat, button);
            }
        }
        presses
    }

    #[test]
    fn a_drag_starts_from_the_latest_press_still_held() {
        let start = |events: &[_]| held(events).take_latest(|_| true).map(|press| press.serial);
        assert_eq!(start(&[]), None);
        assert_eq!(start(&[(1, 1, true)]), Some(0));
        assert_eq!(start(&[(1, 1, true), (1, 1, false)]), None, "let go");
        assert_eq!(start(&[(1, 1, true), (1, 2, true)]), Some(1), "the later of two");
        assert_eq!(start(&[(1, 1, true), (1, 2, true), (1, 2, false)]), Some(0), "the other one");
        assert_eq!(start(&[(1, 1, true), (2, 1, true), (2, 1, false)]), Some(0), "another seat's");
        assert_eq!(start(&[(1, 1, true), (1, 1, true), (1, 1, false)]), None, "a release missed");
    }

    #[test]
    fn a_press_is_used_once_and_goes_with_its_surface_and_its_pointer() {
        let both = [(1, 1, true), (1, 2, true), (2, 1, true)];
        let mut presses = held(&both);
        assert_eq!(presses.take_latest(|&surface| surface != 2).map(|press| press.serial), Some(1));
        assert!(presses.take_latest(|_| true).is_none(), "used up, and the closed window's gone");
        let mut presses = held(&both);
        presses.forget(&2);
        assert_eq!(presses.take_latest(|_| true).map(|press| press.serial), Some(1));
    }

    /// A drag from source 1 with protocol `version`, and what its callback is told.
    fn a_drag(version: u32) -> (Dragging<u32>, mpsc::Receiver<bool>) {
        let (tell, told) = mpsc::channel();
        let ended = Ended(Box::new(move |dropped| tell.send(dropped).unwrap()));
        let drag = OwnedDrag::new(1, version, "file:///a\r\n".into(), ended);
        (Dragging(Mutex::new(Some(drag))), told)
    }

    /// What the callback is told when the drag gets `events` (`true`: the files are let go on a
    /// window; `false`: the drag is over, finished or cancelled) for `source`.
    fn told_after(version: u32, source: u32, events: &[bool]) -> Vec<bool> {
        let (dragging, told) = a_drag(version);
        for &let_go in events {
            if let_go {
                dragging.note_drop(&source);
            } else {
                dragging.end(&source);
            }
        }
        told.try_iter().collect()
    }

    #[test]
    fn the_end_of_a_drag_is_told_once_with_whether_it_was_dropped() {
        assert_eq!(told_after(3, 1, &[]), [], "nothing before it ends");
        assert_eq!(told_after(3, 1, &[false]), [false], "cancelled");
        assert_eq!(told_after(3, 1, &[true]), [], "let go, and still being read");
        assert_eq!(told_after(3, 1, &[true, false]), [true], "let go, then finished or cancelled");
        assert_eq!(told_after(3, 1, &[true, false, false]), [true], "finished, then cancelled");
        assert_eq!(told_after(3, 1, &[false, true, false]), [false], "nothing after the end");
    }

    #[test]
    fn an_older_compositors_drag_counts_as_dropped() {
        assert_eq!(told_after(2, 1, &[]), [], "nothing before it ends");
        assert_eq!(told_after(2, 1, &[false]), [true]);
    }

    #[test]
    fn another_source_is_not_our_drags() {
        assert_eq!(told_after(3, 2, &[true, false]), []);
        let (dragging, _) = a_drag(3);
        assert_eq!(dragging.uris(&1).as_deref(), Some("file:///a\r\n"));
        assert_eq!(dragging.uris(&2), None);
    }

    #[test]
    fn reads_up_to_the_cap_and_refuses_more() {
        assert_eq!(read_with_timeout(pipe_with(&[7; 100]), 100).unwrap().len(), 100);
        let error = read_with_timeout(pipe_with(&[7; 101]), 100).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}
