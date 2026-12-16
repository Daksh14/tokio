//! Socket operations submitted together to the io_uring instance of a runtime.

use crate::io::uring::batch::{self, Batch, InFlight};
use crate::io::uring::buf_pool::{BufPool, Pool, PoolBuf};
use crate::io::uring::read::ReadBuffer;
use crate::io::uring::utils::ArcFd;
use crate::runtime::driver::op::{CancelData, Cancellable, Completable, CqeResult};

use io_uring::squeue::Flags;
use io_uring::{cqueue, opcode, types};
use std::fmt;
use std::future::Future;
use std::io;
use std::mem;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;
use std::task::{ready, Context, Poll};

/// The completion of one operation: its result, and the buffer of a send or a
/// receive.
type Completion = (io::Result<usize>, Option<NetBuf>);

/// The flags of a send. `MSG_WAITALL` keeps sending on a stream socket until
/// the whole buffer is sent, and `MSG_NOSIGNAL` fails with `EPIPE` instead of
/// raising `SIGPIPE` once the peer closed the connection.
const SEND_FLAGS: i32 = libc::MSG_WAITALL | libc::MSG_NOSIGNAL;

/// Socket operations to submit to the io_uring instance of a Tokio runtime.
///
/// Add sends with [`send`] and [`send_zc`], receives with [`recv`] and
/// [`recv_pooled`], and [`nop`], or one per item of an iterator with
/// [`batch`], then submit all of them at once with [`submit`]. They are
/// submitted to the runtime that polls the [`NetSubmit`] future.
///
/// Operations don't depend on each other: they may run in parallel and
/// complete in any order. [`link`] and [`hard_link`] link the last operation to
/// the next one, so the next one starts only after the last one completed. For
/// example, link a request's send to the receive of its reply, or the sends of
/// several buffers on one socket so they go out in order.
///
/// A socket is any open socket descriptor, such as a [`std::net::TcpStream`]
/// or a Tokio [`TcpStream`], blocking or not. Waiting for a peer doesn't block
/// a thread.
///
/// An operation keeps its buffer and socket until the kernel is done with them.
/// Dropping the [`NetSubmit`] future asks the kernel to cancel the operations
/// still in flight, so that a receive doesn't take data meant for a later one.
/// A receive that got data before it was cancelled drops it.
///
/// [`send`]: NetRing::send
/// [`send_zc`]: NetRing::send_zc
/// [`recv`]: NetRing::recv
/// [`recv_pooled`]: NetRing::recv_pooled
/// [`nop`]: NetRing::nop
/// [`batch`]: NetRing::batch
/// [`submit`]: NetRing::submit
/// [`link`]: NetRing::link
/// [`hard_link`]: NetRing::hard_link
/// [`TcpStream`]: crate::net::TcpStream
///
/// # Examples
///
/// Send a request, then wait for the reply only once the request was sent,
/// into a buffer the kernel picks when the reply arrives:
///
/// ```no_run
/// use std::net::TcpStream;
/// use std::sync::Arc;
/// use tokio::io::uring::{BufPool, NetRing};
///
/// # async fn dox() -> std::io::Result<()> {
/// let pool = BufPool::new(16, 4096)?;
/// let stream = Arc::new(TcpStream::connect("127.0.0.1:8080")?);
///
/// let done = NetRing::new()
///     .send(stream.clone(), b"PING\r\n".to_vec())
///     .link()
///     .recv_pooled(stream, &pool)
///     .submit()
///     .await;
///
/// let [(sent, _), (received, reply)] = <[_; 2]>::try_from(done).unwrap();
/// sent?;
/// if received? > 0 {
///     println!("reply: {:?}", &reply.unwrap()[..]);
/// }
/// # Ok(())
/// # }
/// ```
///
/// Send a large buffer without copying it, and get it back once the kernel is
/// done with it:
///
/// ```no_run
/// use std::net::TcpStream;
/// use std::sync::Arc;
/// use tokio::io::uring::NetRing;
///
/// # async fn dox() -> std::io::Result<()> {
/// let stream = Arc::new(TcpStream::connect("127.0.0.1:8080")?);
/// let data = vec![0; 16 << 20];
///
/// let done = NetRing::new().send_zc(stream, data).submit().await;
/// let (sent, data) = done.into_iter().next().unwrap();
/// println!("sent {} bytes", sent?);
/// let data = data.unwrap().into_vec(); // reuse it
/// # drop(data);
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct NetRing {
    /// The operations to submit next, in order.
    entries: Batch<NetOp>,
}

impl NetRing {
    /// Creates a ring with no operations.
    ///
    /// This doesn't need a runtime. The operations are submitted to the
    /// runtime that polls the [`NetSubmit`] future.
    pub fn new() -> NetRing {
        NetRing::default()
    }

    /// Adds a send of `buf` on the connected socket `fd`.
    ///
    /// The send completes with the number of bytes sent, and gives back `buf`.
    /// On a stream socket, the kernel keeps sending until all of `buf` is sent
    /// (`MSG_WAITALL`), so a send of fewer bytes failed partway, and counts as
    /// a failure for a [`link`]. A send of more than `u32::MAX` bytes sends at
    /// most that many.
    ///
    /// Once the peer closed the connection, the send fails with an `EPIPE`
    /// error rather than raise `SIGPIPE`.
    ///
    /// [`link`]: NetRing::link
    pub fn send(&mut self, fd: ArcFd, buf: impl Into<NetBuf>) -> &mut NetRing {
        let buf = buf.into();
        let entry = opcode::Send::new(types::Fd(fd.as_raw_fd()), buf.as_ptr(), send_len(&buf))
            .flags(SEND_FLAGS)
            .build();
        // SAFETY: the entry uses the memory of the buffer, which doesn't move
        // with it, and the descriptor, which the op owns.
        unsafe { self.entries.push(NetOp::Send { fd, buf }, entry) };
        self
    }

    /// Adds a zero-copy send of `buf` on the connected socket `fd`.
    ///
    /// Like [`send`], but the kernel sends the data from `buf` itself, rather
    /// than from a copy. So it keeps `buf` until the network stack is done with
    /// it, which, with TCP, is usually once the peer acknowledged the data, and
    /// the send completes only then.
    ///
    /// It saves copying a large buffer, but takes more work for the kernel than
    /// a copy of a small one. It needs Linux 6.0 or later, and fails with an
    /// `EINVAL` error otherwise. On sockets that don't support it, such as Unix
    /// sockets, it fails with an `EOPNOTSUPP` error.
    ///
    /// [`send`]: NetRing::send
    pub fn send_zc(&mut self, fd: ArcFd, buf: impl Into<NetBuf>) -> &mut NetRing {
        let buf = buf.into();
        let entry = opcode::SendZc::new(types::Fd(fd.as_raw_fd()), buf.as_ptr(), send_len(&buf))
            .flags(SEND_FLAGS)
            .build();
        // SAFETY: the entry uses the memory of the buffer, which doesn't move
        // with it, and the descriptor, which the op owns. The driver keeps the
        // op until the kernel posts its last completion, the one that says it
        // is done with the buffer.
        unsafe { self.entries.push(NetOp::SendZc { fd, buf }, entry) };
        self
    }

    /// Adds a receive from the socket `fd` into the spare capacity of `buf`.
    ///
    /// The receive reads at most `buf.capacity() - buf.len()` bytes, so
    /// reserve capacity in `buf` beforehand. It completes with the number of
    /// bytes received, 0 at the end of the stream, and gives back `buf` with
    /// those bytes appended.
    ///
    /// Unlike a read from a file, a receive of fewer bytes than requested,
    /// even 0, doesn't break a [`link`]: only an error does.
    ///
    /// [`link`]: NetRing::link
    pub fn recv(&mut self, fd: ArcFd, mut buf: Vec<u8>) -> &mut NetRing {
        let (ptr, len) = buf.uring_read_prepare(buf.capacity() - buf.len());
        let entry = opcode::Recv::new(types::Fd(fd.as_raw_fd()), ptr, len).build();
        // SAFETY: the entry uses the heap memory of the buffer, which doesn't
        // move with it, and the descriptor, which the op owns.
        unsafe { self.entries.push(NetOp::Recv { fd, buf }, entry) };
        self
    }

    /// Adds a receive from the socket `fd` into a buffer that the kernel picks
    /// from `pool` when data arrives.
    ///
    /// So the receive holds no buffer while it waits, and doesn't need to know
    /// how many bytes will come: it receives as many as fit in a buffer of the
    /// pool. It completes with the number of bytes received, 0 at the end of
    /// the stream, and gives back the buffer as a [`PoolBuf`], which goes back
    /// to the pool when it is dropped.
    ///
    /// If all the buffers of the pool are handed out when data arrives, the
    /// receive fails with an `ENOBUFS` error. It must be submitted to the
    /// runtime the pool was created on: on another one, it fails with
    /// `ENOBUFS` too.
    ///
    /// Like [`recv`], it doesn't break a [`link`] unless it fails.
    ///
    /// [`recv`]: NetRing::recv
    /// [`link`]: NetRing::link
    pub fn recv_pooled(&mut self, fd: ArcFd, pool: &BufPool) -> &mut NetRing {
        let pool = pool.pool().clone();
        // The kernel picks the buffer, and takes its length from it.
        let entry = opcode::Recv::new(types::Fd(fd.as_raw_fd()), ptr::null_mut(), 0)
            .buf_group(pool.group())
            .build()
            .flags(Flags::BUFFER_SELECT);
        // SAFETY: the entry uses the descriptor, which the op owns, and a
        // buffer of the pool, which the op keeps alive.
        unsafe { self.entries.push(NetOp::RecvPooled { fd, pool }, entry) };
        self
    }

    /// Adds an operation that does nothing and completes successfully.
    pub fn nop(&mut self) -> &mut NetRing {
        // SAFETY: the entry uses no resources.
        unsafe { self.entries.push(NetOp::Nop, opcode::Nop::new().build()) };
        self
    }

    /// Links the last operation to the next one, which then runs only if the
    /// last one succeeded.
    ///
    /// If the last operation fails, the next one and every operation linked
    /// after it complete with an `ECANCELED` error. A send counts as a failure
    /// if it sent fewer bytes than its buffer holds. A receive only counts as
    /// one if it fails.
    ///
    /// Does nothing if no operation was added yet. A link from the last
    /// operation of a submission is ignored.
    pub fn link(&mut self) -> &mut NetRing {
        self.entries.link(Flags::IO_LINK);
        self
    }

    /// Hard links the last operation to the next one, which then runs after
    /// the last one even if it failed.
    ///
    /// This only covers the last operation. If an earlier link was broken, the
    /// next one completes with an `ECANCELED` error too.
    ///
    /// Does nothing if no operation was added yet. A link from the last
    /// operation of a submission is ignored.
    pub fn hard_link(&mut self) -> &mut NetRing {
        self.entries.link(Flags::IO_HARDLINK);
        self
    }

    /// Calls `add` with each item of `items`, in order, to add its operations.
    ///
    /// The operations don't depend on each other unless `add` links them with
    /// [`link`] or [`hard_link`]. A link from the last operation of an item
    /// reaches the first operation of the next item.
    ///
    /// # Examples
    ///
    /// Send chunks on a socket in order, without a copy, and stop at the first
    /// one that fails:
    ///
    /// ```no_run
    /// use std::net::TcpStream;
    /// use std::sync::Arc;
    /// use tokio::io::uring::NetRing;
    ///
    /// # async fn dox(chunks: Vec<Vec<u8>>) -> std::io::Result<()> {
    /// let stream = Arc::new(TcpStream::connect("127.0.0.1:8080")?);
    ///
    /// let done = NetRing::new()
    ///     .batch(chunks, |ring, chunk| ring.send_zc(stream.clone(), chunk).link())
    ///     .submit()
    ///     .await;
    ///
    /// for (sent, _) in done {
    ///     sent?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`link`]: NetRing::link
    /// [`hard_link`]: NetRing::hard_link
    pub fn batch<I, F>(&mut self, items: I, mut add: F) -> &mut NetRing
    where
        I: IntoIterator,
        F: FnMut(&mut NetRing, I::Item) -> &mut NetRing,
    {
        let items = items.into_iter();
        // Most callers add one operation per item.
        self.entries.reserve(items.size_hint().0);
        for item in items {
            add(self, item);
        }
        self
    }

    /// Submits the operations added since the last submission, and waits until
    /// all of them completed.
    ///
    /// The operations are submitted to the io_uring instance of the current
    /// runtime when the returned future is first polled. The output has one
    /// completion per operation, in the order the operations were added.
    ///
    /// # Errors
    ///
    /// If the operations can't be submitted, each one completes with the
    /// error, and gives back its buffer unless the kernel may still use it.
    /// This happens if the future is first polled:
    ///
    /// - outside of a Tokio runtime.
    /// - on a runtime without an io_uring instance, which fails with an
    ///   [`Unsupported`] error. For example, the runtime was built without
    ///   [`enable_io_uring`], or the kernel doesn't support io_uring or blocks
    ///   it.
    ///
    /// Operations that are linked must fit in the io_uring submission queue
    /// together, so a submission with links fails with an [`InvalidInput`]
    /// error if it has more operations than the queue has entries.
    ///
    /// [`Unsupported`]: std::io::ErrorKind::Unsupported
    /// [`enable_io_uring`]: crate::runtime::Builder::enable_io_uring
    /// [`InvalidInput`]: std::io::ErrorKind::InvalidInput
    pub fn submit(&mut self) -> NetSubmit {
        NetSubmit {
            state: State::Idle(mem::take(&mut self.entries)),
        }
    }
}

impl fmt::Debug for NetRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetRing")
            .field("len", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// The number of bytes a send of `buf` asks for. There is a cap on how many
/// one operation sends.
fn send_len(buf: &NetBuf) -> u32 {
    u32::try_from(buf.len()).unwrap_or(u32::MAX)
}

/// The buffer of a send or a receive of a [`NetRing`].
///
/// It dereferences to the bytes it holds.
#[derive(Debug)]
pub enum NetBuf {
    /// A buffer of the caller.
    Vec(Vec<u8>),
    /// A buffer of a [`BufPool`], which goes back to the pool when it is
    /// dropped.
    Pooled(PoolBuf),
}

impl NetBuf {
    /// Converts it into a `Vec`. A pooled buffer is copied, and goes back to
    /// its pool.
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            NetBuf::Vec(vec) => vec,
            NetBuf::Pooled(buf) => buf.to_vec(),
        }
    }
}

impl Deref for NetBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            NetBuf::Vec(vec) => vec,
            NetBuf::Pooled(buf) => buf,
        }
    }
}

impl DerefMut for NetBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            NetBuf::Vec(vec) => vec,
            NetBuf::Pooled(buf) => buf,
        }
    }
}

impl AsRef<[u8]> for NetBuf {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl From<Vec<u8>> for NetBuf {
    fn from(vec: Vec<u8>) -> NetBuf {
        NetBuf::Vec(vec)
    }
}

impl From<PoolBuf> for NetBuf {
    fn from(buf: PoolBuf) -> NetBuf {
        NetBuf::Pooled(buf)
    }
}

/// An operation of a [`NetRing`]. It owns the memory its entry points into.
// The descriptors are only kept open until the ops complete, so they aren't
// read.
#[allow(dead_code)]
pub(crate) enum NetOp {
    Send { fd: ArcFd, buf: NetBuf },
    SendZc { fd: ArcFd, buf: NetBuf },
    Recv { fd: ArcFd, buf: Vec<u8> },
    RecvPooled { fd: ArcFd, pool: Arc<Pool> },
    Nop,
}

impl NetOp {
    /// Whether the op may wait for the peer for as long as it likes.
    pub(crate) fn waits_for_peer(&self) -> bool {
        !matches!(self, NetOp::Nop)
    }
}

impl Completable for NetOp {
    type Output = Completion;

    fn complete(self, cqe: CqeResult) -> Completion {
        let result = cqe.result.map(|n| n as usize);
        match self {
            NetOp::Send { buf, .. } | NetOp::SendZc { buf, .. } => (result, Some(buf)),
            NetOp::Recv { mut buf, .. } => {
                if let Ok(n) = result {
                    // SAFETY: the kernel wrote `n` bytes into the spare
                    // capacity of the buffer.
                    unsafe { buf.set_len(buf.len() + n) };
                }
                (result, Some(NetBuf::Vec(buf)))
            }
            NetOp::RecvPooled { pool, .. } => {
                let len = *result.as_ref().unwrap_or(&0);
                // SAFETY: the entry named the group of `pool`, which no other
                // pool has while `pool` exists, so the kernel picked this
                // buffer from `pool`, and wrote `len` bytes into it.
                let buf =
                    cqueue::buffer_select(cqe.flags).and_then(|bid| unsafe { pool.take(bid, len) });
                match result {
                    Ok(_) => (result, buf.map(NetBuf::Pooled)),
                    // A buffer that a failed receive kept anyway goes back to
                    // the pool.
                    Err(_) => (result, None),
                }
            }
            NetOp::Nop => (result, None),
        }
    }

    fn complete_with_error(self, error: io::Error) -> Completion {
        match self {
            NetOp::Send { buf, .. } | NetOp::SendZc { buf, .. } => (Err(error), Some(buf)),
            NetOp::Recv { buf, .. } => (Err(error), Some(NetBuf::Vec(buf))),
            NetOp::RecvPooled { .. } | NetOp::Nop => (Err(error), None),
        }
    }

    fn complete_after_cancel(error: io::Error) -> Completion {
        (Err(error), None)
    }
}

impl Cancellable for NetOp {
    fn cancel(self) -> CancelData {
        CancelData::Net(self)
    }
}

impl fmt::Debug for NetOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NetOp::Send { .. } => "Send",
            NetOp::SendZc { .. } => "SendZc",
            NetOp::Recv { .. } => "Recv",
            NetOp::RecvPooled { .. } => "RecvPooled",
            NetOp::Nop => "Nop",
        })
    }
}

/// Submits the operations of a [`NetRing`] and waits until all of them
/// completed.
///
/// Returned by [`NetRing::submit`].
///
/// Dropping it asks the kernel to cancel the operations still in flight. They
/// keep their buffers and sockets until they complete.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct NetSubmit {
    state: State,
}

enum State {
    /// Not submitted yet.
    Idle(Batch<NetOp>),
    /// Submitted to the io_uring of the runtime that first polled it.
    Running(InFlight<NetOp>),
    Done,
}

impl Future for NetSubmit {
    type Output = Vec<Completion>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<Completion>> {
        let this = self.get_mut();

        if let State::Idle(_) = this.state {
            let State::Idle(entries) = mem::replace(&mut this.state, State::Done) else {
                unreachable!()
            };
            if entries.is_empty() {
                return Poll::Ready(Vec::new());
            }

            let handle = match batch::uring_handle() {
                Ok(handle) => handle,
                // Nothing was pushed, so every operation gives back its buffer.
                Err(error) => return Poll::Ready(entries.fail(&error)),
            };
            match entries.submit(handle, cx.waker()) {
                Ok(in_flight) => this.state = State::Running(in_flight),
                Err((_, done)) => return Poll::Ready(done),
            }
        }

        let State::Running(in_flight) = &mut this.state else {
            panic!("`NetSubmit` polled after completion");
        };
        ready!(in_flight.poll(cx));

        let State::Running(in_flight) = mem::replace(&mut this.state, State::Done) else {
            unreachable!()
        };
        Poll::Ready(in_flight.complete())
    }
}

impl fmt::Debug for NetSubmit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (state, len) = match &self.state {
            State::Idle(entries) => ("idle", entries.len()),
            State::Running(in_flight) => ("submitted", in_flight.len()),
            State::Done => ("done", 0),
        };
        f.debug_struct("NetSubmit")
            .field("len", &len)
            .field("state", &state)
            .finish_non_exhaustive()
    }
}
