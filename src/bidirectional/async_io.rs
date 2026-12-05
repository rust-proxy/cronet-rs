use std::future::poll_fn;
use std::io::{self, Read};
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{BidirectionalStream, Operation, StreamHandle, Terminal, terminal_to_err};
use crate::naive_conn::{Handshake, response_status};
use crate::{CronetError, NaiveClient, padding::PaddingManager, sys};

// A framed Naive payload has a 16-bit length. Limit in-flight storage to one
// chunk per direction, including after the connection switches to plain I/O.
const CHUNK: usize = u16::MAX as usize;

// An async task may disappear with native I/O in flight. Only synchronous
// client shutdown waits for these terminal callbacks to post stream destruction.
#[derive(Default)]
pub(crate) struct StreamCleanup {
    pending: Mutex<usize>,
    done: Condvar,
}

impl StreamCleanup {
    pub(super) fn finished(&self) {
        let mut pending = self.pending.lock().unwrap();
        *pending -= 1;
        if *pending == 0 {
            self.done.notify_all();
        }
    }

    pub(crate) fn wait(&self) {
        drop(
            self.done
                .wait_while(self.pending.lock().unwrap(), |n| *n != 0)
                .unwrap(),
        );
    }
}

#[derive(Default)]
pub(super) struct AsyncState {
    pub(super) cleanup: Option<Arc<StreamCleanup>>,
    pub(super) headers: Option<Waker>,
    pub(super) reader: Option<Waker>,
    pub(super) writer: Option<Waker>,
    // The native annotation owns a reference to Shared through the terminal
    // callback. Moving or dropping a Rust future never invalidates these allocations.
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
}

fn register(slot: &mut Option<Waker>, cx: &Context<'_>) {
    match slot {
        Some(waker) => waker.clone_from(cx.waker()),
        None => *slot = Some(cx.waker().clone()),
    }
}

#[derive(PartialEq, Eq)]
enum WriteSide {
    Open,
    Ending,
    Closed,
}

/// A padded CONNECT tunnel implementing Tokio's `AsyncRead` and `AsyncWrite`.
///
/// Obtain it with [`NaiveClient::dial_async`]. Reads and writes may progress
/// independently with [`tokio::io::split`](https://docs.rs/tokio/latest/tokio/io/fn.split.html).
/// A successful write accepts bytes into one bounded native send buffer;
/// flush waits for its completion. Shutdown half-closes only the write side.
/// Dropping a pending read future preserves unread bytes for the next read.
///
/// Dropping the tunnel requests cancellation without waiting on the executor.
/// Use [`Self::close`] to await the terminal callback explicitly.
pub struct AsyncNaiveConn<'client> {
    stream: BidirectionalStream,
    padding: PaddingManager,
    available: Range<usize>,
    write_side: WriteSide,
    client: &'client NaiveClient,
}

impl<'a> AsyncNaiveConn<'a> {
    pub(crate) async fn connect(
        client: &'a NaiveClient,
        stream: BidirectionalStream,
    ) -> Result<Self, CronetError> {
        let this = Self {
            stream,
            padding: PaddingManager::new(),
            available: 0..0,
            write_side: WriteSide::Open,
            client,
        };
        {
            let mut state = this.stream.shared.mutex.lock().unwrap();
            state.async_io = Some(Box::default());
        }
        poll_fn(|cx| {
            let mut state = this.stream.shared.mutex.lock().unwrap();
            if let Some(headers) = &state.headers {
                return Poll::Ready(
                    Handshake::AwaitingHeaders.resolve(|| response_status(headers)),
                );
            }
            if let Some(outcome) = state.callbacks.outcome() {
                return Poll::Ready(Err(terminal_to_err(outcome)));
            }
            register(&mut state.async_io.as_mut().unwrap().headers, cx);
            Poll::Pending
        })
        .await?;
        Ok(this)
    }

    /// Request cancellation and wait asynchronously until Cronet releases the stream's buffers.
    pub async fn close(&mut self) {
        self.stream.cancel();
        poll_fn(|cx| {
            let mut state = self.stream.shared.mutex.lock().unwrap();
            if state.callbacks.outcome().is_some() {
                return Poll::Ready(());
            }
            register(&mut state.async_io.as_mut().unwrap().headers, cx);
            Poll::Pending
        })
        .await
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut state = self.stream.shared.mutex.lock().unwrap();
        let terminal = state.callbacks.outcome();
        if let Some(t @ (Terminal::Canceled | Terminal::Failed(_))) = terminal {
            return Poll::Ready(Err(io::Error::other(terminal_to_err(t))));
        }
        if matches!(state.write, Operation::Pending) && terminal.is_none() {
            register(&mut state.async_io.as_mut().unwrap().writer, cx);
            return Poll::Pending;
        }
        state.write = Operation::Idle;
        if self.write_side == WriteSide::Ending {
            self.write_side = WriteSide::Closed;
        }
        Poll::Ready(Ok(()))
    }

    // Called only after poll_drain, so Cronet has released the previous buffer.
    fn submit_write(&mut self, data: &[u8], end: bool) -> io::Result<()> {
        let stream = &self.stream;
        let raw = stream.handle.started().map_err(io::Error::other)?;
        let mut state = stream.shared.mutex.lock().unwrap();
        if let Some(t) = state.callbacks.outcome() {
            return Err(io::Error::other(terminal_to_err(t)));
        }
        let (ptr, len) = if end {
            (super::EMPTY_WRITE.as_ptr(), 0)
        } else {
            let buf = &mut state.async_io.as_mut().unwrap().write_buf;
            self.padding.encode_chunk(data, buf);
            (buf.as_ptr(), buf.len())
        };
        state.write = Operation::Pending;
        drop(state);
        // Completion can race the return from this call. No lock is held, and
        // the allocation is untouched until a completion or terminal callback.
        let rc = unsafe { sys::bidirectional_stream_write(raw, ptr, len as i32, end) };
        if rc <= 0 {
            stream.shared.mutex.lock().unwrap().write = Operation::Idle;
            return Err(submission_error(rc, "native stream rejected write"));
        }
        if end {
            self.write_side = WriteSide::Ending;
        } else {
            self.padding.commit_chunk();
        }
        Ok(())
    }
}

fn submission_error(rc: i32, reason: &'static str) -> io::Error {
    io::Error::other(if rc < 0 {
        CronetError::Net(crate::NetError(rc))
    } else {
        CronetError::Config(reason.into())
    })
}

impl Drop for AsyncNaiveConn<'_> {
    fn drop(&mut self) {
        let StreamHandle::Started(raw) = self.stream.handle else {
            return;
        };
        self.stream.request_cancel(raw);
        let mut state = self.stream.shared.mutex.lock().unwrap();
        self.stream.handle = StreamHandle::Destroyed;
        if state.callbacks.outcome().is_some() {
            drop(state);
            unsafe { sys::bidirectional_stream_destroy(raw) };
        } else {
            let cleanup = &self.client.stream_cleanup;
            *cleanup.pending.lock().unwrap() += 1;
            state.async_io.as_mut().unwrap().cleanup = Some(cleanup.clone());
        }
    }
}

// Feed the existing incremental padding decoder only bytes that have already
// arrived. A drained chunk is WouldBlock until the native stream reaches EOF.
struct Received<'a> {
    bytes: &'a [u8],
    eof: bool,
}

impl Read for Received<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.bytes.is_empty() && !self.eof && !out.is_empty() {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            self.bytes.read(out)
        }
    }
}

impl AsyncRead for AsyncNaiveConn<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if dst.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        let stream = &this.stream;
        let raw = stream.handle.started().map_err(io::Error::other)?;
        let mut state = stream.shared.mutex.lock().unwrap();
        if let Operation::Completed(n) = state.read {
            if n < 0 {
                return Poll::Ready(Err(io::Error::other(CronetError::Net(crate::NetError(n)))));
            }
            this.available = 0..n as usize;
            state.read = if n == 0 {
                Operation::Ended
            } else {
                Operation::Idle
            };
        }
        let terminal = state.callbacks.outcome();
        let eof = matches!(state.read, Operation::Ended) || terminal == Some(Terminal::Succeeded);
        if !this.available.is_empty() || eof {
            let buf = &state.async_io.as_ref().unwrap().read_buf;
            let mut received = Received {
                bytes: &buf[this.available.clone()],
                eof,
            };
            let result = this.padding.read_with_padding(
                &mut received,
                dst.initialize_unfilled_to(dst.remaining().min(CHUNK)),
            );
            this.available.start = this.available.end - received.bytes.len();
            match result {
                Ok((n, _)) => {
                    dst.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
        if let Some(t) = terminal {
            return Poll::Ready(Err(io::Error::other(terminal_to_err(t))));
        }
        let pending = matches!(state.read, Operation::Pending);
        let io = state.async_io.as_mut().unwrap();
        register(&mut io.reader, cx);
        if pending {
            return Poll::Pending;
        }
        io.read_buf.resize(CHUNK, 0);
        let ptr = io.read_buf.as_mut_ptr();
        state.read = Operation::Pending;
        drop(state);
        let rc = unsafe { sys::bidirectional_stream_read(raw, ptr, CHUNK as i32) };
        if rc <= 0 {
            let mut state = stream.shared.mutex.lock().unwrap();
            state.read = Operation::Idle;
            state.async_io.as_mut().unwrap().reader.take();
            return Poll::Ready(Err(submission_error(rc, "native stream rejected read")));
        }
        Poll::Pending
    }
}

impl AsyncWrite for AsyncNaiveConn<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.write_side != WriteSide::Open {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        ready!(self.poll_drain(cx))?;
        let n = data.len().min(CHUNK);
        self.submit_write(&data[..n], false)?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_drain(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_drain(cx))?;
        if self.write_side == WriteSide::Closed {
            return Poll::Ready(Ok(()));
        }
        self.submit_write(&[], true)?;
        self.poll_drain(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bidirectional::{Shared, on_canceled, on_read_completed};
    use std::sync::{
        Weak,
        atomic::{AtomicUsize, Ordering},
    };
    use std::task::Wake;

    struct Task {
        shared: Weak<Shared>,
        wakes: AtomicUsize,
    }

    impl Wake for Task {
        fn wake(self: Arc<Self>) {
            assert!(self.shared.upgrade().unwrap().mutex.try_lock().is_ok());
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn callbacks_wake_the_latest_waiter_after_releasing_the_lock() {
        let shared = Arc::new(Shared::new(None));
        let task = || {
            Arc::new(Task {
                shared: Arc::downgrade(&shared),
                wakes: AtomicUsize::new(0),
            })
        };
        let (old_reader, reader, writer) = (task(), task(), task());
        let (old_waker, new_waker) = (Waker::from(old_reader.clone()), Waker::from(reader.clone()));
        let native_buffer = {
            let mut state = shared.mutex.lock().unwrap();
            state.read = Operation::Pending;
            let io = state.async_io.insert(Box::default());
            io.read_buf.resize(4, 0);
            register(&mut io.reader, &Context::from_waker(&old_waker));
            register(&mut io.reader, &Context::from_waker(&new_waker));
            io.writer = Some(Waker::from(writer.clone()));
            io.read_buf.as_mut_ptr()
        };
        // Mirror the two pointer fields in the C stream and transfer the
        // annotation reference exactly as a successful native start does.
        let fields = [std::ptr::null::<Shared>(), Arc::into_raw(shared.clone())];
        let raw = sys::RawBidirectionalStream(fields.as_ptr() as usize);
        unsafe { native_buffer.write(42) };
        on_read_completed(raw, native_buffer.cast(), 1);
        assert_eq!(old_reader.wakes.load(Ordering::Relaxed), 0);
        assert_eq!(reader.wakes.load(Ordering::Relaxed), 1);
        assert_eq!(writer.wakes.load(Ordering::Relaxed), 0);
        on_canceled(raw);
        assert_eq!(writer.wakes.load(Ordering::Relaxed), 1);
        assert_eq!(Arc::strong_count(&shared), 1);
        let state = shared.mutex.lock().unwrap();
        assert_eq!(state.async_io.as_ref().unwrap().read_buf[0], 42);
        assert!(matches!(state.read, Operation::Completed(1)));
        assert_eq!(state.callbacks.outcome(), Some(Terminal::Canceled));
    }
}
