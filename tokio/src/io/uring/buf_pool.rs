//! Pools of buffers that the kernel picks from when data arrives, so that a
//! receive doesn't need a buffer of its own while it waits, nor to know how
//! many bytes will come.
//!
//! A pool is a buffer ring registered with the io_uring instance of a runtime,
//! which [`io_uring_buf_ring`] creates and fills. A receive names the pool's
//! buffer group, and its completion says which buffer the kernel filled. That
//! buffer is out of the ring until it is given back.

use crate::io::uring::batch;
use crate::loom::sync::atomic::{AtomicBool, Ordering};
use crate::loom::sync::Mutex;
use crate::runtime::Handle;

use io_uring_buf_ring::IoUringBufRing;
use slab::Slab;
use std::fmt;
use std::io;
use std::mem;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;

/// The most buffers a pool can have: the kernel's limit on the entries of a
/// buffer ring.
const MAX_BUFFERS: u16 = 1 << 15;

/// The buffer group ids of the pools that exist.
///
/// A group id names a pool in the io_uring instance it is registered with. Ids
/// are unique across runtimes, so that a receive submitted to another runtime
/// finds no pool, rather than another one. An id is only reused once nothing
/// can use its pool anymore.
static GROUP_IDS: Mutex<Slab<()>> = Mutex::const_new(Slab::new());

/// A pool of buffers that the kernel picks from to receive data.
///
/// A receive added with [`NetRing::recv_pooled`] doesn't take a buffer: when
/// data arrives, the kernel picks a buffer from the pool and fills it. So the
/// receive doesn't need to know how many bytes will come, and many receives
/// that wait for data share a few buffers instead of holding one each.
///
/// The receive gives back the buffer as a [`PoolBuf`], which goes back to the
/// pool when it is dropped. While all the buffers are handed out, receives fail
/// with an `ENOBUFS` error.
///
/// A pool is registered with the io_uring instance of the runtime it is created
/// on, and only works with receives submitted to that runtime. Dropping it
/// unregisters it: receives that didn't pick a buffer yet fail with `ENOBUFS`,
/// and the buffers already handed out stay valid until they are dropped.
///
/// [`NetRing::recv_pooled`]: crate::io::uring::NetRing::recv_pooled
///
/// # Examples
///
/// Receive from a socket without knowing how many bytes will come:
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
/// let done = NetRing::new().recv_pooled(stream, &pool).submit().await;
/// let (received, buf) = done.into_iter().next().unwrap();
/// if received? > 0 {
///     println!("received {:?}", &buf.unwrap()[..]);
/// }
/// # Ok(())
/// # }
/// ```
pub struct BufPool {
    pool: Arc<Pool>,
    /// The runtime whose io_uring instance the pool is registered with.
    handle: Handle,
}

impl BufPool {
    /// Creates a pool of `count` buffers of `size` bytes each, and registers
    /// it with the io_uring instance of the current runtime.
    ///
    /// The buffers are allocated up front.
    ///
    /// # Errors
    ///
    /// This fails with:
    ///
    /// - an [`InvalidInput`] error if `count` is 0 or more than 32768, or if
    ///   `size` is 0 or doesn't fit in a `u32`.
    /// - an error when called outside of a Tokio runtime.
    /// - an [`Unsupported`] error on a runtime without an io_uring instance.
    /// - an `EINVAL` error if the kernel doesn't support buffer rings, which
    ///   need Linux 5.19 or later.
    ///
    /// [`InvalidInput`]: std::io::ErrorKind::InvalidInput
    /// [`Unsupported`]: std::io::ErrorKind::Unsupported
    pub fn new(count: u16, size: usize) -> io::Result<BufPool> {
        if count == 0 || count > MAX_BUFFERS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a buffer pool has between 1 and 32768 buffers",
            ));
        }
        // The kernel takes the length of a buffer as a `u32`.
        if size == 0 || u32::try_from(size).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the buffers of a pool hold between 1 and `u32::MAX` bytes",
            ));
        }

        let handle = batch::uring_handle()?;
        let group = alloc_group()?;
        let bufs = {
            let ctx = handle.inner.driver().io().get_uring().lock();
            IoUringBufRing::new_with_flags(ctx.ring(), count, group, size, 0)
        };
        let bufs = match bufs {
            Ok(bufs) => bufs,
            Err(error) => {
                // Nothing was registered under this id.
                free_group(group);
                return Err(error);
            }
        };

        let pool = Pool {
            bufs: Mutex::new(Some(bufs)),
            group,
            count,
            size,
            unregistered: AtomicBool::new(false),
        };
        Ok(BufPool {
            pool: Arc::new(pool),
            handle,
        })
    }

    /// The pool that receives take a buffer from.
    pub(crate) fn pool(&self) -> &Arc<Pool> {
        &self.pool
    }
}

impl Drop for BufPool {
    fn drop(&mut self) {
        let ctx = self.handle.inner.driver().io().get_uring().lock();
        let Some(uring) = &ctx.uring else {
            return;
        };
        // If this fails, the kernel may still use the buffers, so the pool
        // keeps them forever.
        if uring
            .submitter()
            .unregister_buf_ring(self.pool.group)
            .is_ok()
        {
            self.pool.unregistered.store(true, Ordering::Release);
        }
    }
}

impl fmt::Debug for BufPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pool.fmt(f)
    }
}

/// The buffers of a [`BufPool`], which the receives that may pick one of them,
/// and the buffers handed out, keep alive.
pub(crate) struct Pool {
    /// `None` once dropped.
    ///
    /// The ring isn't safe to give buffers back to from several threads at
    /// once, so it is locked.
    bufs: Mutex<Option<IoUringBufRing<Vec<u8>>>>,
    group: u16,
    count: u16,
    size: usize,
    /// Whether the pool was unregistered from the io_uring instance, so that
    /// the kernel no longer picks its buffers.
    unregistered: AtomicBool,
}

impl Pool {
    /// The buffer group id that receives name to pick a buffer of this pool.
    pub(crate) fn group(&self) -> u16 {
        self.group
    }

    /// Takes the buffer `bid`, which the kernel filled with `len` bytes.
    ///
    /// Returns `None` if the pool has no such buffer.
    ///
    /// # Safety
    ///
    /// The kernel picked the buffer `bid` of this pool for a receive that
    /// completed, and wrote `len` bytes into it. So the buffer is out of the
    /// ring, and no other `PoolBuf` holds it.
    pub(crate) unsafe fn take(self: &Arc<Self>, bid: u16, len: usize) -> Option<PoolBuf> {
        let bufs = self.bufs.lock();
        // SAFETY: no other `PoolBuf` holds this buffer, and the pool only
        // borrows a buffer while it is locked.
        let mut buf = unsafe { bufs.as_ref()?.get_buf(bid, len)? };
        let ptr = NonNull::from(&mut *buf).cast::<u8>();
        // The buffer goes back to the ring when the `PoolBuf` is dropped.
        mem::forget(buf);

        Some(PoolBuf {
            pool: self.clone(),
            ptr,
            len,
            bid,
        })
    }

    /// Gives the buffer `bid` back to the ring, so the kernel can pick it.
    fn give_back(&self, bid: u16) {
        let bufs = self.bufs.lock();
        if let Some(bufs) = bufs.as_ref() {
            // SAFETY: the `PoolBuf` that held this buffer is gone. Dropping the
            // borrowed buffer adds it back to the ring.
            drop(unsafe { bufs.get_buf(bid, 0) });
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let Some(bufs) = self.bufs.lock().take() else {
            return;
        };

        if self.unregistered.load(Ordering::Acquire) {
            // SAFETY: the pool is unregistered, and no receive that may have
            // picked a buffer is left, as each one keeps the pool alive.
            unsafe { IoUringBufRing::drop(bufs) };
            free_group(self.group);
        }
        // Otherwise the kernel may still pick the buffers. A ring only frees
        // them when told to, so they leak, and the id stays reserved.
    }
}

impl fmt::Debug for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufPool")
            .field("count", &self.count)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// A buffer of a [`BufPool`] that the kernel filled with received data.
///
/// It dereferences to the bytes received. It goes back to its pool when it is
/// dropped, so that the kernel can pick it again. Keep it only as long as
/// needed, or copy the bytes out: while all buffers of the pool are handed out,
/// receives from it fail.
///
/// It can be sent back as is, without copying it, with [`NetRing::send`] or
/// [`NetRing::send_zc`].
///
/// [`NetRing::send`]: crate::io::uring::NetRing::send
/// [`NetRing::send_zc`]: crate::io::uring::NetRing::send_zc
pub struct PoolBuf {
    pool: Arc<Pool>,
    /// The start of the buffer, which holds `len` bytes that the kernel wrote.
    ptr: NonNull<u8>,
    len: usize,
    /// The id of the buffer in its pool.
    bid: u16,
}

// SAFETY: a `PoolBuf` owns its buffer until it is dropped: the buffer is out of
// the ring, so the kernel doesn't write to it, and no other `PoolBuf` holds it.
unsafe impl Send for PoolBuf {}
// SAFETY: see above. Shared access only reads the buffer.
unsafe impl Sync for PoolBuf {}

impl Deref for PoolBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the buffer holds `len` bytes that the kernel wrote, and this
        // `PoolBuf` owns it.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for PoolBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as for `deref`, and `&mut self` makes the access unique.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl AsRef<[u8]> for PoolBuf {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Drop for PoolBuf {
    fn drop(&mut self) {
        self.pool.give_back(self.bid);
    }
}

impl fmt::Debug for PoolBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolBuf")
            .field("bid", &self.bid)
            .field("len", &self.len)
            .finish()
    }
}

/// Reserves a buffer group id.
fn alloc_group() -> io::Result<u16> {
    let mut ids = GROUP_IDS.lock();
    let slot = ids.vacant_entry();
    let id = u16::try_from(slot.key())
        .map_err(|_| io::Error::other("too many buffer pools exist at once"))?;
    slot.insert(());
    Ok(id)
}

/// Frees a buffer group id that nothing uses anymore.
fn free_group(id: u16) {
    GROUP_IDS.lock().remove(usize::from(id));
}
