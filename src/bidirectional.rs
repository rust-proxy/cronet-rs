//! Bidirectional stream types for Cronet.
//!
//! Maps to cronet-go's bidirectional_stream_*.go files. Provides the low-level
//! stream interface and the higher-level connection wrapper.
//!
//! ## Callback / lifetime model
//!
//! Cronet's `bidirectional_stream` API is asynchronous: completions are
//! delivered on the engine's network thread via a `bidirectional_stream_callback`
//! table. The C library retains both the callback table pointer and the stream's
//! `annotation` for the lifetime of the stream, so neither may dangle.
//!
//! We satisfy that with:
//! - a single **`'static` callback table** ([`CALLBACKS`]) of `extern "C"`
//!   trampolines — its address is valid forever;
//! - a per-stream [`Shared`] state behind an `Arc`. On start, one `Arc` ref is handed to
//!   the C side via the stream `annotation` ([`Arc::into_raw`]); the terminal
//!   callback (`on_succeeded`/`on_failed`/`on_canceled`) reclaims it. Because the
//!   C side holds a strong ref until a terminal event, the state can never be
//!   freed while a callback might still fire — no use-after-free even if the Rust
//!   `BidirectionalStream` is dropped early.
//!
//! Synchronous methods (`wait_for_headers`, `read`, `write`) block on a condvar
//! until the matching callback fires (or the stream terminates / times out).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::os::raw::c_char;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::{CronetError, NetError};
use crate::sys;

#[cfg(feature = "tokio")]
mod async_io;
#[cfg(feature = "tokio")]
pub use async_io::AsyncNaiveConn;
#[cfg(feature = "tokio")]
pub(crate) use async_io::StreamCleanup;

/// Default time the blocking helpers wait for a callback before giving up.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

// Cronet requires a non-null address even for a zero-length END_STREAM.
static EMPTY_WRITE: [u8; 1] = [0];

// ---------------------------------------------------------------------------
// BidirectionalStreamEngine
// ---------------------------------------------------------------------------

/// The StreamEngine, obtained from an Engine. Used to create bidirectional streams.
#[derive(Clone, Copy, Debug)]
pub struct BidirectionalStreamEngine {
    raw: sys::RawStreamEngine,
}

impl BidirectionalStreamEngine {
    pub(crate) fn from_raw(raw: sys::RawStreamEngine) -> Self {
        Self { raw }
    }

    /// Create a new bidirectional stream that forwards events to `callback`.
    pub fn create_stream(
        &self,
        callback: Arc<Mutex<dyn BidirectionalStreamCallback + Send>>,
    ) -> BidirectionalStream {
        BidirectionalStream::new(self.raw, Some(callback))
    }
}

// ---------------------------------------------------------------------------
// BidirectionalStreamCallback trait
// ---------------------------------------------------------------------------

/// Callback trait for bidirectional stream events.
///
/// Implementors are invoked on the engine's **network thread**, so they must not
/// block or re-enter the stream. The `stream` argument is the raw stream handle
/// value (for identification only).
pub trait BidirectionalStreamCallback {
    fn on_stream_ready(&mut self, stream: u64);
    fn on_response_headers_received(
        &mut self,
        stream: u64,
        headers: HashMap<String, String>,
        negotiated_protocol: String,
    );
    fn on_read_completed(&mut self, stream: u64, bytes_read: i32);
    fn on_write_completed(&mut self, stream: u64);
    fn on_response_trailers_received(&mut self, stream: u64, trailers: HashMap<String, String>);
    fn on_succeeded(&mut self, stream: u64);
    fn on_failed(&mut self, stream: u64, net_error: i32);
    fn on_canceled(&mut self, stream: u64);
}

// ---------------------------------------------------------------------------
// Shared per-stream state
// ---------------------------------------------------------------------------

/// Terminal outcome of a stream — at most one is ever set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Terminal {
    Succeeded,
    Failed(i32),
    Canceled,
}

#[derive(Clone, Copy)]
enum CallbackState {
    Open,
    CancelRequested,
    Finished(Terminal),
}

impl CallbackState {
    fn outcome(self) -> Option<Terminal> {
        match self {
            Self::Finished(result) => Some(result),
            Self::Open | Self::CancelRequested => None,
        }
    }
}

/// Each direction has one caller and one outstanding native buffer at most.
#[derive(Clone, Copy)]
enum Operation<T> {
    Idle,
    Pending,
    Completed(T),
    Ended,
}

impl<T: Copy> Operation<T> {
    // A completion can arrive immediately before the terminal callback. Deliver
    // its bytes first, even if both callbacks ran before the caller woke up.
    fn result(&mut self, terminal: Option<Terminal>, success: T) -> Option<Result<T, CronetError>> {
        let result = match *self {
            Self::Completed(value) => Ok(value),
            _ => match terminal? {
                Terminal::Succeeded => Ok(success),
                other => Err(terminal_to_err(other)),
            },
        };
        *self = Self::Idle;
        Some(result)
    }
}

struct Inner {
    #[cfg(feature = "tokio")]
    async_io: Option<Box<async_io::AsyncState>>,
    headers: Option<HashMap<String, String>>,
    read: Operation<i32>,
    write: Operation<()>,
    callbacks: CallbackState,
}

/// State shared between the Rust side and the C callbacks for one stream.
struct Shared {
    mutex: Mutex<Inner>,
    cond: Condvar,
    user_cb: Option<Arc<Mutex<dyn BidirectionalStreamCallback + Send>>>,
}

impl Shared {
    fn new(user_cb: Option<Arc<Mutex<dyn BidirectionalStreamCallback + Send>>>) -> Self {
        Self {
            mutex: Mutex::new(Inner {
                #[cfg(feature = "tokio")]
                async_io: None,
                headers: None,
                read: Operation::Idle,
                write: Operation::Idle,
                callbacks: CallbackState::Open,
            }),
            user_cb,
            cond: Condvar::new(),
        }
    }
}

fn terminal_to_err(t: Terminal) -> CronetError {
    match t {
        Terminal::Succeeded => CronetError::ConnectionClosed,
        Terminal::Failed(net) => CronetError::Net(NetError(net)),
        Terminal::Canceled => CronetError::Canceled,
    }
}

// ---------------------------------------------------------------------------
// C callback trampolines
// ---------------------------------------------------------------------------

/// Recover the `*const Shared` stored in the stream's `annotation` field.
///
/// `bidirectional_stream` is laid out as `{ void* obj; void* annotation; }`, so
/// the annotation we passed to `bidirectional_stream_create` lives one pointer
/// past the stream address.
#[inline]
fn shared_ptr(stream: sys::RawBidirectionalStream) -> *const Shared {
    unsafe {
        let base = stream.0 as *const *const std::ffi::c_void;
        *base.add(1) as *const Shared
    }
}

/// Borrow the shared state for a non-terminal callback. Safe because the C side
/// holds a strong `Arc` ref until a terminal callback runs.
#[inline]
unsafe fn shared<'a>(stream: sys::RawBidirectionalStream) -> &'a Shared {
    unsafe { &*shared_ptr(stream) }
}

unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

unsafe fn headers_to_map(
    arr: *const sys::RawBidirectionalStreamHeaderArray,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if arr.is_null() {
        return map;
    }
    let arr = unsafe { &*arr };
    if arr.headers.is_null() || arr.count == 0 {
        return map;
    }
    let slice = unsafe { std::slice::from_raw_parts(arr.headers, arr.count) };
    for h in slice {
        let key = unsafe { cstr(h.key) };
        if !key.is_empty() {
            map.insert(key, unsafe { cstr(h.value) });
        }
    }
    map
}

extern "C" fn on_stream_ready(stream: sys::RawBidirectionalStream) {
    let sh = unsafe { shared(stream) };
    if let Some(cb) = &sh.user_cb {
        cb.lock().unwrap().on_stream_ready(stream.0 as u64);
    }
}

extern "C" fn on_response_headers_received(
    stream: sys::RawBidirectionalStream,
    headers: *const sys::RawBidirectionalStreamHeaderArray,
    negotiated_protocol: *const c_char,
) {
    let map = unsafe { headers_to_map(headers) };
    let proto = unsafe { cstr(negotiated_protocol) };
    let sh = unsafe { shared(stream) };
    let mut state = sh.mutex.lock().unwrap();
    state.headers = Some(map.clone());
    #[cfg(feature = "tokio")]
    let wake = state.async_io.as_mut().and_then(|io| io.headers.take());
    drop(state);
    sh.cond.notify_all();
    #[cfg(feature = "tokio")]
    if let Some(waker) = wake {
        waker.wake();
    }
    if let Some(cb) = &sh.user_cb {
        cb.lock()
            .unwrap()
            .on_response_headers_received(stream.0 as u64, map, proto);
    }
}

extern "C" fn on_read_completed(
    stream: sys::RawBidirectionalStream,
    _data: *mut c_char,
    bytes_read: i32,
) {
    // `_data` aliases the buffer we handed to bidirectional_stream_read(); the
    // bytes are already in it. We only need the count.
    let sh = unsafe { shared(stream) };
    let mut state = sh.mutex.lock().unwrap();
    state.read = Operation::Completed(bytes_read);
    #[cfg(feature = "tokio")]
    let wake = state.async_io.as_mut().and_then(|io| io.reader.take());
    drop(state);
    sh.cond.notify_all();
    #[cfg(feature = "tokio")]
    if let Some(waker) = wake {
        waker.wake();
    }
    if let Some(cb) = &sh.user_cb {
        cb.lock()
            .unwrap()
            .on_read_completed(stream.0 as u64, bytes_read);
    }
}

extern "C" fn on_write_completed(stream: sys::RawBidirectionalStream, _data: *const c_char) {
    let sh = unsafe { shared(stream) };
    let mut state = sh.mutex.lock().unwrap();
    state.write = Operation::Completed(());
    #[cfg(feature = "tokio")]
    let wake = state.async_io.as_mut().and_then(|io| io.writer.take());
    drop(state);
    sh.cond.notify_all();
    #[cfg(feature = "tokio")]
    if let Some(waker) = wake {
        waker.wake();
    }
    if let Some(cb) = &sh.user_cb {
        cb.lock().unwrap().on_write_completed(stream.0 as u64);
    }
}

extern "C" fn on_response_trailers_received(
    stream: sys::RawBidirectionalStream,
    trailers: *const sys::RawBidirectionalStreamHeaderArray,
) {
    let map = unsafe { headers_to_map(trailers) };
    let sh = unsafe { shared(stream) };
    if let Some(cb) = &sh.user_cb {
        cb.lock()
            .unwrap()
            .on_response_trailers_received(stream.0 as u64, map);
    }
}

/// Shared tail for the three terminal callbacks: record the outcome, wake any
/// waiter, forward to the observer, then reclaim the C side's `Arc` ref.
fn finish(stream: sys::RawBidirectionalStream, outcome: Terminal) {
    let ptr = shared_ptr(stream);
    // Start transfers this strong reference before the native call can post
    // any callbacks. The native API delivers exactly one terminal callback.
    let sh = unsafe { Arc::from_raw(ptr) };
    let mut state = sh.mutex.lock().unwrap();
    state.callbacks = CallbackState::Finished(outcome);
    #[cfg(feature = "tokio")]
    let (wake, cleanup) = state
        .async_io
        .as_mut()
        .map(|io| {
            (
                [io.headers.take(), io.reader.take(), io.writer.take()],
                io.cleanup.take(),
            )
        })
        .unwrap_or_default();
    drop(state);
    sh.cond.notify_all();
    #[cfg(feature = "tokio")]
    if let Some(cleanup) = cleanup {
        // The async owner handed destruction to this final callback.
        unsafe { sys::bidirectional_stream_destroy(stream) };
        cleanup.finished();
    }
    #[cfg(feature = "tokio")]
    for waker in wake.into_iter().flatten() {
        waker.wake();
    }
    if let Some(cb) = &sh.user_cb {
        let mut guard = cb.lock().unwrap();
        match outcome {
            Terminal::Succeeded => guard.on_succeeded(stream.0 as u64),
            Terminal::Failed(net) => guard.on_failed(stream.0 as u64, net),
            Terminal::Canceled => guard.on_canceled(stream.0 as u64),
        }
    }
}

extern "C" fn on_succeeded(stream: sys::RawBidirectionalStream) {
    finish(stream, Terminal::Succeeded);
}

extern "C" fn on_failed(stream: sys::RawBidirectionalStream, net_error: i32) {
    finish(stream, Terminal::Failed(net_error));
}

extern "C" fn on_canceled(stream: sys::RawBidirectionalStream) {
    finish(stream, Terminal::Canceled);
}

/// The single, `'static` callback table shared by every stream.
static CALLBACKS: sys::RawBidirectionalStreamCallback = sys::RawBidirectionalStreamCallback {
    on_stream_ready: Some(on_stream_ready),
    on_response_headers_received: Some(on_response_headers_received),
    on_read_completed: Some(on_read_completed),
    on_write_completed: Some(on_write_completed),
    on_response_trailers_received: Some(on_response_trailers_received),
    on_succeeded: Some(on_succeeded),
    on_failed: Some(on_failed),
    on_canceled: Some(on_canceled),
};

// ---------------------------------------------------------------------------
// BidirectionalStream
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum StreamHandle {
    Created(sys::RawBidirectionalStream),
    Started(sys::RawBidirectionalStream),
    Destroyed,
}

impl StreamHandle {
    fn started(self) -> Result<sys::RawBidirectionalStream, CronetError> {
        match self {
            Self::Started(raw) => Ok(raw),
            Self::Created(_) => Err(CronetError::Config("stream not started".into())),
            Self::Destroyed => Err(CronetError::ConnectionClosed),
        }
    }
}

/// A bidirectional stream over HTTP/2 or QUIC.
pub struct BidirectionalStream {
    handle: StreamHandle,
    shared: Arc<Shared>,
}

impl BidirectionalStream {
    pub(crate) fn for_connection(engine: &BidirectionalStreamEngine) -> Self {
        Self::new(engine.raw, None)
    }

    fn new(
        raw_engine: sys::RawStreamEngine,
        user_cb: Option<Arc<Mutex<dyn BidirectionalStreamCallback + Send>>>,
    ) -> Self {
        let shared = Arc::new(Shared::new(user_cb));
        let annotation = Arc::as_ptr(&shared) as usize;
        let raw = unsafe { sys::bidirectional_stream_create(raw_engine, annotation, &CALLBACKS) };
        Self {
            handle: StreamHandle::Created(raw),
            shared,
        }
    }

    /// Start the stream.
    pub fn start(
        &mut self,
        method: &str,
        url: &str,
        headers: &HashMap<String, String>,
        priority: i32,
        end_of_stream: bool,
    ) -> std::result::Result<(), CronetError> {
        let raw = match self.handle {
            StreamHandle::Created(raw) => raw,
            StreamHandle::Started(_) => {
                return Err(CronetError::Config("stream already started".into()));
            }
            StreamHandle::Destroyed => return Err(CronetError::ConnectionClosed),
        };
        let c_method =
            CString::new(method).map_err(|_| CronetError::Config("method contains null".into()))?;
        let c_url =
            CString::new(url).map_err(|_| CronetError::Config("url contains null".into()))?;

        // Keep the CStrings alive until the call returns.
        let mut c_keys: Vec<CString> = Vec::with_capacity(headers.len());
        let mut c_vals: Vec<CString> = Vec::with_capacity(headers.len());
        let mut c_headers: Vec<sys::RawBidirectionalStreamHeader> =
            Vec::with_capacity(headers.len());
        for (key, value) in headers {
            let c_key = CString::new(key.as_str())
                .map_err(|_| CronetError::Config("header key contains null".into()))?;
            let c_val = CString::new(value.as_str())
                .map_err(|_| CronetError::Config("header value contains null".into()))?;
            c_headers.push(sys::RawBidirectionalStreamHeader {
                key: c_key.as_ptr(),
                value: c_val.as_ptr(),
            });
            c_keys.push(c_key);
            c_vals.push(c_val);
        }

        let header_array = sys::RawBidirectionalStreamHeaderArray {
            count: c_headers.len(),
            capacity: c_headers.len(),
            headers: c_headers.as_ptr(),
        };
        let header_ptr = if c_headers.is_empty() {
            std::ptr::null()
        } else {
            &header_array as *const _
        };

        // A rejected start posts no callbacks. Only an accepted start leaves
        // the annotation reference with the network thread.
        let annotation = Arc::into_raw(self.shared.clone());
        let result = unsafe {
            sys::bidirectional_stream_start(
                raw,
                c_url.as_ptr(),
                priority,
                c_method.as_ptr(),
                header_ptr,
                end_of_stream,
            )
        };
        if result != 0 {
            unsafe { drop(Arc::from_raw(annotation)) };
            return Err(CronetError::Net(NetError(result)));
        }
        if end_of_stream {
            self.shared.mutex.lock().unwrap().write = Operation::Ended;
        }
        self.handle = StreamHandle::Started(raw);
        Ok(())
    }

    /// Block until response headers arrive, returning them. Errors if the stream
    /// terminates first or the wait times out.
    pub fn wait_for_headers(
        &self,
        timeout: Duration,
    ) -> std::result::Result<HashMap<String, String>, CronetError> {
        self.handle.started()?;
        let deadline = Instant::now() + timeout;
        let mut g = self.shared.mutex.lock().unwrap();
        loop {
            if let Some(h) = &g.headers {
                return Ok(h.clone());
            }
            if let Some(t) = g.callbacks.outcome() {
                return Err(terminal_to_err(t));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(CronetError::Config("timed out waiting for headers".into()));
            }
            let (ng, _) = self.shared.cond.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    /// Read up to `buf.len()` bytes. Returns the number read (0 = end of stream).
    ///
    /// Issues an async `bidirectional_stream_read` and blocks until the matching
    /// `on_read_completed` (or a terminal event) fires. `buf` is borrowed for the
    /// whole call, so the buffer cronet writes into stays valid.
    pub fn read(&mut self, buf: &mut [u8]) -> std::result::Result<i32, CronetError> {
        self.read_shared(buf)
    }

    // Called by the unique read half after splitting. The independent write
    // half may wait for its completion concurrently.
    fn read_shared(&self, buf: &mut [u8]) -> std::result::Result<i32, CronetError> {
        let raw = self.handle.started()?;
        {
            let mut g = self.shared.mutex.lock().unwrap();
            match g.callbacks.outcome() {
                Some(Terminal::Succeeded) => return Ok(0),
                Some(t) => return Err(terminal_to_err(t)),
                None if buf.is_empty() || matches!(g.read, Operation::Ended) => return Ok(0),
                None => g.read = Operation::Pending,
            }
        }

        let len = buf.len() as i32;
        let rc = unsafe { sys::bidirectional_stream_read(raw, buf.as_mut_ptr(), len) };
        let mut g = self.shared.mutex.lock().unwrap();
        if rc <= 0 {
            g.read = Operation::Idle;
            return if rc < 0 {
                Err(CronetError::Net(NetError(rc)))
            } else {
                Err(CronetError::Config("native stream rejected read".into()))
            };
        }
        loop {
            let terminal = g.callbacks.outcome();
            if let Some(result) = g.read.result(terminal, 0) {
                if matches!(result, Ok(0)) {
                    g.read = Operation::Ended;
                }
                return result;
            }
            // Idle tunnels are valid. Cancellation wakes this wait and the
            // terminal callback guarantees Cronet no longer owns `buf`.
            g = self.shared.cond.wait(g).unwrap();
        }
    }

    /// Write `buf`, blocking until `on_write_completed` (or a terminal event).
    pub fn write(
        &mut self,
        buf: &[u8],
        end_of_stream: bool,
    ) -> std::result::Result<i32, CronetError> {
        self.write_shared(buf, end_of_stream)
    }

    fn write_shared(
        &self,
        buf: &[u8],
        end_of_stream: bool,
    ) -> std::result::Result<i32, CronetError> {
        let raw = self.handle.started()?;
        {
            let mut g = self.shared.mutex.lock().unwrap();
            if let Some(t) = g.callbacks.outcome() {
                return Err(terminal_to_err(t));
            }
            if matches!(g.write, Operation::Ended) {
                return Err(CronetError::ConnectionClosed);
            }
            g.write = Operation::Pending;
        }

        let len = buf.len() as i32;
        // Cronet rejects a null buffer even for a zero-length END_STREAM.
        // Use static storage so the pointer also remains valid until callback.
        let data = if buf.is_empty() {
            EMPTY_WRITE.as_ptr()
        } else {
            buf.as_ptr()
        };
        let rc = unsafe { sys::bidirectional_stream_write(raw, data, len, end_of_stream) };
        let mut g = self.shared.mutex.lock().unwrap();
        if rc <= 0 {
            g.write = Operation::Idle;
            return if rc < 0 {
                Err(CronetError::Net(NetError(rc)))
            } else {
                Err(CronetError::Config("native stream rejected write".into()))
            };
        }
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        loop {
            let terminal = g.callbacks.outcome();
            if let Some(result) = g.write.result(terminal, ()) {
                if end_of_stream && result.is_ok() {
                    g.write = Operation::Ended;
                }
                return result.map(|()| len);
            }
            let now = Instant::now();
            if now >= deadline {
                // Keep the borrowed buffer alive until cancellation completes.
                // Returning on timeout alone lets Cronet retain a dangling
                // pointer into the caller's write buffer.
                drop(g);
                self.cancel();
                g = self.shared.mutex.lock().unwrap();
                while g.callbacks.outcome().is_none() && matches!(g.write, Operation::Pending) {
                    g = self.shared.cond.wait(g).unwrap();
                }
                g.write = Operation::Idle;
                return Err(CronetError::Config("timed out waiting for write".into()));
            }
            let (ng, _) = self.shared.cond.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    /// Flush pending writes.
    pub fn flush(&self) {
        if let StreamHandle::Started(raw) = self.handle {
            unsafe { sys::bidirectional_stream_flush(raw) }
        }
    }

    /// Cancel the stream.
    pub fn cancel(&self) {
        if let StreamHandle::Started(raw) = self.handle {
            self.request_cancel(raw);
        }
    }

    fn request_cancel(&self, raw: sys::RawBidirectionalStream) {
        let mut state = self.shared.mutex.lock().unwrap();
        if matches!(state.callbacks, CallbackState::Open) {
            state.callbacks = CallbackState::CancelRequested;
            drop(state);
            unsafe { sys::bidirectional_stream_cancel(raw) };
        }
    }

    /// Wait (best-effort) for any terminal event, up to `timeout`.
    fn wait_terminal(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.shared.mutex.lock().unwrap();
        while g.callbacks.outcome().is_none() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (ng, _) = self.shared.cond.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
        true
    }

    /// Destroy the stream.
    pub fn destroy(&mut self) {
        let raw = match std::mem::replace(&mut self.handle, StreamHandle::Destroyed) {
            StreamHandle::Destroyed => return,
            StreamHandle::Created(raw) => raw,
            StreamHandle::Started(raw) => {
                self.request_cancel(raw);
                let _ = self.wait_terminal(Duration::from_secs(2));
                raw
            }
        };
        unsafe { sys::bidirectional_stream_destroy(raw) };
    }
}

impl Drop for BidirectionalStream {
    fn drop(&mut self) {
        self.destroy();
    }
}

// Safe: all interior state is either a pointer-sized handle or behind a Mutex.
unsafe impl Send for BidirectionalStream {}

// Public I/O methods still require exclusive access. Shared I/O is only
// exposed through one non-cloneable read half and one write half. All callback
// state is synchronized, cancellation is thread-safe, and Arc keeps the native
// stream alive until both operations have completed.
unsafe impl Sync for BidirectionalStream {}

/// The unique reader of a split bidirectional stream.
pub struct ReadHalf(Arc<BidirectionalStream>);

/// The unique writer of a split bidirectional stream.
pub struct WriteHalf {
    stream: Arc<BidirectionalStream>,
}

impl WriteHalf {
    fn end_stream_sent(&self) -> bool {
        matches!(
            self.stream.shared.mutex.lock().unwrap().write,
            Operation::Ended
        )
    }

    /// Send END_STREAM after all preceding writes, preserving the read half.
    /// Repeated successful shutdowns are harmless; later writes fail.
    pub fn shutdown(&mut self) -> std::io::Result<()> {
        if !self.end_stream_sent() {
            self.stream
                .write_shared(&[], true)
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

/// Cancels in-flight I/O without owning either directional half.
#[derive(Clone)]
pub struct StreamCancel(Arc<BidirectionalStream>);

impl StreamCancel {
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

impl Read for ReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.read_shared(buf) {
            Ok(n) => Ok(n as usize),
            Err(CronetError::ConnectionClosed) => Ok(0),
            Err(error) => Err(std::io::Error::other(error)),
        }
    }
}

impl Write for WriteHalf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.end_stream_sent() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "write half is shut down",
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        self.stream
            .write_shared(buf, false)
            .map(|n| n as usize)
            .map_err(std::io::Error::other)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.end_stream_sent() {
            self.stream.flush();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// BidirectionalConn
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq)]
enum ConnectionState {
    Open,
    Closed,
}

/// A connection-oriented wrapper around `BidirectionalStream`.
///
/// Implements `Read` and `Write` for use as an I/O stream.
pub struct BidirectionalConn {
    stream: Arc<BidirectionalStream>,
    state: ConnectionState,
}

impl BidirectionalConn {
    pub(crate) fn cancel_handle(&self) -> StreamCancel {
        StreamCancel(self.stream.clone())
    }

    pub(crate) fn into_split(self) -> (ReadHalf, WriteHalf, StreamCancel) {
        let stream = self.stream;
        (
            ReadHalf(stream.clone()),
            WriteHalf {
                stream: stream.clone(),
            },
            StreamCancel(stream),
        )
    }
    pub fn new(stream_engine: &BidirectionalStreamEngine) -> Self {
        Self::from_stream(BidirectionalStream::for_connection(stream_engine))
    }

    pub(crate) fn from_stream(stream: BidirectionalStream) -> Self {
        Self {
            stream: Arc::new(stream),
            state: ConnectionState::Open,
        }
    }

    /// Start the connection.
    pub fn start(
        &mut self,
        method: &str,
        url: &str,
        headers: &HashMap<String, String>,
        priority: i32,
        end_of_stream: bool,
    ) -> std::result::Result<(), CronetError> {
        if self.state == ConnectionState::Closed {
            return Err(CronetError::ConnectionClosed);
        }
        Arc::get_mut(&mut self.stream)
            .ok_or_else(|| CronetError::Config("cannot start a shared stream".into()))?
            .start(method, url, headers, priority, end_of_stream)
    }

    /// Wait for response headers (handshake).
    pub fn wait_for_headers(
        &mut self,
    ) -> std::result::Result<HashMap<String, String>, CronetError> {
        self.stream.wait_for_headers(DEFAULT_TIMEOUT)
    }

    /// Close the connection.
    pub fn close(&mut self) -> std::result::Result<(), CronetError> {
        if self.state == ConnectionState::Open {
            self.state = ConnectionState::Closed;
            self.stream.cancel();
        }
        Ok(())
    }

    /// Flush the underlying stream.
    pub fn flush(&self) {
        self.stream.flush();
    }
}

impl Read for BidirectionalConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.state == ConnectionState::Closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "connection closed",
            ));
        }
        match self.stream.read_shared(buf) {
            Ok(n) => Ok(n as usize),
            // A clean remote close surfaces as EOF, not an error.
            Err(CronetError::ConnectionClosed) => Ok(0),
            Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e)),
        }
    }
}

impl Write for BidirectionalConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.state == ConnectionState::Closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "connection closed",
            ));
        }
        self.stream
            .write_shared(buf, false)
            .map(|_| buf.len())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush();
        Ok(())
    }
}

// BidirectionalStream owns cancellation and destruction, including when this
// wrapper is dropped without an explicit close().

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_headers_outlive_the_native_buffer() {
        let headers = {
            let value = CString::new("200").unwrap();
            let entry = sys::RawBidirectionalStreamHeader {
                key: c":status".as_ptr(),
                value: value.as_ptr(),
            };
            let array = sys::RawBidirectionalStreamHeaderArray {
                count: 1,
                capacity: 1,
                headers: &entry,
            };
            // The native callback only lends the array and its strings for this call.
            unsafe { headers_to_map(&array) }
        };
        assert_eq!(headers[":status"], "200");
    }

    #[test]
    fn deliver_completed_read_before_the_terminal_event() {
        let mut read = Operation::Completed(7);
        let terminal = Some(Terminal::Failed(-2));
        assert_eq!(read.result(terminal, 0).unwrap().unwrap(), 7);
        assert!(matches!(
            read.result(terminal, 0),
            Some(Err(CronetError::Net(NetError(-2))))
        ));
        let mut pending = Operation::Pending;
        assert!(pending.result(None, 0).is_none());
        assert_eq!(
            pending
                .result(Some(Terminal::Succeeded), 0)
                .unwrap()
                .unwrap(),
            0
        );
    }
}
