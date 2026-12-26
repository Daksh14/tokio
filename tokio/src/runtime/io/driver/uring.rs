use io_uring::{squeue::Entry, IoUring, Probe};
use mio::unix::SourceFd;
use slab::Slab;

use crate::runtime::driver::op::CancelData;
use crate::runtime::driver::op::CqeResult;
use crate::runtime::driver::op::{Cancellable, Lifecycle};
use crate::{io::Interest, loom::sync::Mutex};

use super::{Handle, TOKEN_WAKEUP};

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::{io, mem, task::Waker};

const DEFAULT_RING_SIZE: u32 = 256;

fn register_probe(uring: &IoUring, probe: &mut Probe) -> io::Result<()> {
    match uring.submitter().register_probe(probe) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
            // The kernel does not support IORING_REGISTER_PROBE.
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        }
        Err(e) => Err(e),
    }
}

pub(crate) struct UringContext {
    pub(crate) uring: Option<io_uring::IoUring>,
    pub(crate) ops: slab::Slab<Lifecycle>,
    /// Reports completions of a worker's ring to epoll.
    eventfd: Option<OwnedFd>,
    /// A worker's ring could not be created, so it uses the shared one.
    unavailable: bool,
}

impl UringContext {
    pub(crate) fn new() -> Self {
        Self {
            ops: Slab::new(),
            uring: None,
            eventfd: None,
            unavailable: false,
        }
    }

    pub(crate) fn ring(&self) -> &io_uring::IoUring {
        self.uring.as_ref().expect("io_uring not initialized")
    }

    pub(crate) fn ring_mut(&mut self) -> &mut io_uring::IoUring {
        self.uring.as_mut().expect("io_uring not initialized")
    }

    pub(crate) fn dispatch_completions(&mut self) {
        let ops = &mut self.ops;
        let Some(uring) = self.uring.as_mut() else {
            // Uring is not initialized yet.
            return;
        };

        let cq = uring.completion();

        for cqe in cq {
            let idx = cqe.user_data() as usize;

            match ops.get_mut(idx) {
                Some(lifecycle @ Lifecycle::Waiting(_)) => {
                    let Lifecycle::Waiting(waker) =
                        mem::replace(lifecycle, Lifecycle::Completed(cqe))
                    else {
                        unreachable!()
                    };
                    waker.wake_by_ref();
                }
                Some(Lifecycle::Cancelled(cancel_data)) => {
                    if let CancelData::Open(_) = cancel_data {
                        if let Ok(fd) = CqeResult::from(cqe).result {
                            // SAFETY: the successful CQE result provides
                            // a non-negative integer, and the event is
                            // related to an open operation.
                            unsafe { OwnedFd::from_raw_fd(fd as i32) };
                        }
                    }
                    // Op future was cancelled, so we discard the result.
                    ops.remove(idx);
                }
                Some(other) => {
                    panic!("unexpected lifecycle for slot {idx}: {other:?}");
                }
                None => {
                    panic!("no op at index {idx}");
                }
            }
        }

        // `cq`'s drop gets called here, updating the latest head pointer
    }

    /// Dispatches completions, including those that did not fit the queue.
    pub(super) fn dispatch_all(&mut self) {
        self.dispatch_completions();
        while self
            .uring
            .as_mut()
            .is_some_and(|uring| uring.submission().cq_overflow())
        {
            // PANIC: we risk losing cqe if there's a cq overflow
            self.submit()
                .expect("failed to flush io_uring completion queue overflow");
            self.dispatch_completions();
        }
    }

    pub(crate) fn submit(&mut self) -> io::Result<()> {
        loop {
            // Errors from io_uring_enter: https://man7.org/linux/man-pages/man2/io_uring_enter.2.html#ERRORS
            match self.ring().submit() {
                Ok(_) => {
                    if self.ring_mut().submission().is_empty() {
                        return Ok(());
                    }
                }

                // If the submission queue is full, we dispatch completions and try again.
                Err(ref e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    self.dispatch_completions();
                }
                Err(ref e) if e.raw_os_error() == Some(libc::EINTR) => {}
                // For other errors, we currently return the error as is.
                Err(e) => {
                    return Err(e);
                }
            }
        }
    }

    pub(crate) fn remove_op(&mut self, index: usize) -> Lifecycle {
        self.ops.remove(index)
    }
}

/// Drop the driver, cancelling any in-progress ops and waiting for them to terminate.
impl Drop for UringContext {
    fn drop(&mut self) {
        if self.uring.is_none() {
            // Uring is not initialized or not supported.
            return;
        }

        // Make sure we flush the submission queue before dropping the driver.
        if !self.ring_mut().submission().is_empty() {
            if let Err(error) = self.submit() {
                // The kernel may still be using resources from previously submitted operations.
                mem::forget(mem::take(&mut self.ops));
                panic!("Internal error when dropping driver: {error:?}");
            }
        }

        let mut ops = std::mem::take(&mut self.ops);

        // Remove all completed ops since we don't need to wait for them.
        ops.retain(|_, lifecycle| !matches!(lifecycle, Lifecycle::Completed(_)));

        while !ops.is_empty() {
            // Wait until at least one completion is available.
            match self.ring_mut().submit_and_wait(1) {
                Ok(_) => {}
                // A failed wait can still leave completions available. Drain them below
                // before retrying, retaining resources for operations that remain pending.
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EINTR | libc::EBUSY | libc::EAGAIN)
                    ) => {}
                Err(error) => {
                    // The kernel may still be using the resources held by pending operations.
                    mem::forget(ops);
                    panic!("Internal error when dropping driver: {error:?}");
                }
            }

            for cqe in self.ring_mut().completion() {
                let idx = cqe.user_data() as usize;

                if let Some(Lifecycle::Cancelled(CancelData::Open(_))) = ops.get_mut(idx) {
                    if let Ok(fd) = CqeResult::from(cqe).result {
                        // SAFETY: the successful CQE result provides
                        // a non-negative integer, and the event is
                        // related to an open operation.
                        unsafe { OwnedFd::from_raw_fd(fd as i32) };
                    }
                };

                ops.remove(idx);
            }
        }
    }
}

impl Handle {
    pub(crate) fn get_uring(&self) -> &Mutex<UringContext> {
        &self.uring_contexts[0]
    }

    /// The ring of an operation, and its slot there.
    pub(crate) fn locate_op(&self, id: usize) -> (&Mutex<UringContext>, usize) {
        let rings = self.uring_contexts.len();
        (&self.uring_contexts[id % rings], id / rings)
    }

    /// The ring for operations of the current thread.
    fn current_ring(&self) -> usize {
        #[cfg(feature = "rt-multi-thread")]
        return crate::runtime::context::with_scheduler(|cx| match cx {
            Some(crate::runtime::scheduler::Context::MultiThread(cx)) => cx.uring_index(self),
            _ => 0,
        });
        #[cfg(not(feature = "rt-multi-thread"))]
        0
    }

    /// Adds a ring for each worker, which is created when first used.
    #[cfg(feature = "rt-multi-thread")]
    pub(crate) fn add_worker_rings(&mut self, workers: usize) {
        self.uring_contexts = (0..=workers)
            .map(|_| Mutex::new(UringContext::new()))
            .collect();
    }

    fn init_worker_ring(&self, ring: usize, ctx: &mut UringContext) -> io::Result<()> {
        let uring = IoUring::new(DEFAULT_RING_SIZE)?;
        // Muting an eventfd needs Linux 5.8. This is a feature of 5.9.
        if !uring.params().is_feature_poll_32bits() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // SAFETY: a valid descriptor is new, so nothing else owns it.
        let eventfd = unsafe {
            match libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) {
                -1 => return Err(io::Error::last_os_error()),
                fd => OwnedFd::from_raw_fd(fd),
            }
        };
        let fd = eventfd.as_raw_fd();
        uring.submitter().register_eventfd(fd)?;
        // An odd number after `TOKEN_SIGNAL`.
        let token = mio::Token(ring * 2 + 1);
        self.registry
            .register(&mut SourceFd(&fd), token, Interest::READABLE.to_mio())?;
        ctx.uring = Some(uring);
        ctx.eventfd = Some(eventfd);
        Ok(())
    }

    /// Whether the ring has entries to submit.
    #[cfg(feature = "rt-multi-thread")]
    pub(crate) fn has_queued_ops(&self, ring: usize) -> bool {
        self.is_uring_probed()
            && self.uring_contexts[ring]
                .lock()
                .uring
                .as_mut()
                .is_some_and(|uring| !uring.submission().is_empty())
    }

    /// Submits the queued entries of a ring, and dispatches completions.
    pub(crate) fn turn_ring(&self, ring: usize) {
        let mut ctx = self.uring_contexts[ring].lock();
        loop {
            ctx.dispatch_all();

            let Some(uring) = ctx.uring.as_mut() else {
                return;
            };
            let to_submit = uring.submission().len();
            if to_submit == 0 {
                return;
            }

            // Most operations complete while they are submitted. They are dispatched
            // below, so don't wake the driver for them.
            let ring_fd = uring.as_raw_fd();
            let mute = ctx.eventfd.is_some();
            if mute {
                ctx.ring_mut().completion().disable_eventfd();
            }

            // Let other threads use the ring in the meantime.
            drop(ctx);
            // SAFETY: no pointers are passed, and the ring stays open as it is never
            // replaced. The kernel only reads entries that were pushed, which are
            // not written again before it has consumed them.
            let ret = unsafe {
                let sigset = std::ptr::null::<libc::sigset_t>();
                libc::syscall(
                    libc::SYS_io_uring_enter,
                    ring_fd,
                    to_submit as u32,
                    0u32,
                    0u32,
                    sigset,
                    0usize,
                )
            };
            let err = io::Error::last_os_error();
            ctx = self.uring_contexts[ring].lock();

            if mute {
                // Later completions signal the eventfd, and `dispatch_all` sees the
                // earlier ones.
                ctx.ring_mut().completion().enable_eventfd();
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }

            // The entries are still queued after a temporary error.
            let retry = [libc::EAGAIN, libc::ENOMEM, libc::EBUSY, libc::EINTR];
            if ret < 0 && !err.raw_os_error().is_some_and(|e| retry.contains(&e)) {
                panic!("failed to submit io_uring operations: {err:?}");
            }
        }
    }

    /// Returns `true` if io_uring has already been initialized and the given
    /// opcode is supported. Returns `false` if io_uring hasn't been
    /// initialized yet or is unsupported. Unlike `check_and_init`, this
    /// doesn't attempt initialization.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn is_uring_ready(&self, opcode: u8) -> bool {
        self.uring_probe
            .get()
            .and_then(|opt| opt.as_ref())
            .is_some_and(|probe| probe.is_supported(opcode))
    }

    /// Returns `true` if the io_uring probe has already been attempted
    /// (regardless of whether io_uring is supported). Returns `false` if
    /// no probe has been attempted yet.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn is_uring_probed(&self) -> bool {
        self.uring_probe.get().is_some()
    }

    /// Check if the io_uring context is initialized. If not, it will try to initialize it.
    /// Then, check if the provided opcode is supported.
    ///
    /// If both the context initialization succeeds and the opcode is supported,
    /// this returns `Ok(true)`.
    /// If either io_uring is unsupported or the opcode is unsupported,
    /// this returns `Ok(false)`.
    /// An error is returned if an io_uring syscall returns an unexpected error value.
    ///
    /// TODO: This would like to be a synchronous function,
    /// but we require `OnceLock::get_or_try_init`.
    /// <https://github.com/rust-lang/rust/issues/109737>
    pub(crate) async fn check_and_init(&self, opcode: u8) -> io::Result<bool> {
        let probe = self
            .uring_probe
            .get_or_try_init(|| async {
                let mut probe = Probe::new();
                match self.try_init(&mut probe) {
                    Ok(()) => Ok(Some(probe)),
                    // If the system doesn't support io_uring, we set the probe to `None`.
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => Ok(None),
                    // If we get EPERM, io-uring syscalls may be blocked (for example, by seccomp).
                    // In this case, we try to fall back to spawn_blocking for this and future operations.
                    // See also: https://github.com/tokio-rs/tokio/issues/7691
                    Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(None),
                    // For other system errors, we just return it.
                    Err(e) => Err(e),
                }
            })
            .await?;

        Ok(probe
            .as_ref()
            .is_some_and(|probe| probe.is_supported(opcode)))
    }

    /// Initialize the io_uring context if it hasn't been initialized yet.
    ///
    /// The ring is stored only after the reactor accepts its fd. A failure
    /// there drops the ring, so the following attempt can create another one.
    /// An existing ring stays stored, and this call fills `probe` from it.
    fn try_init(&self, probe: &mut Probe) -> io::Result<()> {
        let mut guard = self.get_uring().lock();
        if let Some(uring) = guard.uring.as_ref() {
            // The stored ring is already registered. Fill this probe from it.
            return register_probe(uring, probe);
        }

        let uring = IoUring::new(DEFAULT_RING_SIZE)?;
        register_probe(&uring, probe)?;

        let fd = uring.as_raw_fd();
        let mut source = SourceFd(&fd);
        self.registry
            .register(&mut source, TOKEN_WAKEUP, Interest::READABLE.to_mio())?;
        guard.uring = Some(uring);
        Ok(())
    }

    /// Register an operation with the io_uring.
    ///
    /// If this is the first io_uring operation, it will also initialize the io_uring context.
    /// If io_uring isn't supported, this function returns an `ENOSYS` error, so the caller can
    /// perform custom handling, such as falling back to an alternative mechanism.
    ///
    /// # Safety
    ///
    /// Callers must ensure that parameters of the entry (such as buffer) are valid and will
    /// be valid for the entire duration of the operation, otherwise it may cause memory problems.
    pub(crate) unsafe fn register_op(&self, entry: Entry, waker: Waker) -> io::Result<usize> {
        assert!(self.uring_probe.initialized());

        // Uring is initialized.

        let mut ring = self.current_ring();
        let mut guard = self.uring_contexts[ring].lock();
        if guard.uring.is_none() && !guard.unavailable {
            guard.unavailable = self.init_worker_ring(ring, &mut guard).is_err();
        }
        if guard.unavailable {
            ring = 0;
            guard = self.get_uring().lock();
        }
        let ctx = &mut *guard;
        let is_first = ctx.ring_mut().submission().is_empty();
        let index = ctx.ops.insert(Lifecycle::Waiting(waker));
        let entry = entry.user_data(index as u64);

        // `entry` has not been pushed yet, so a submit error here means it never
        // reached the kernel and we can drop the slot before returning.
        let submit_before_push = |ctx: &mut UringContext| -> io::Result<()> {
            if let Err(e) = ctx.submit() {
                ctx.remove_op(index);
                return Err(e);
            }
            Ok(())
        };

        // SAFETY: entry is valid for the entire duration of the operation
        while unsafe { ctx.ring_mut().submission().push(&entry).is_err() } {
            // If the submission queue is full, flush it to the kernel and retry.
            submit_before_push(ctx)?;
        }

        // The driver submits the shared ring. Workers submit theirs when they run out
        // of tasks.
        if ring == 0 && is_first {
            self.unpark();
        }

        Ok(index * self.uring_contexts.len() + ring)
    }

    pub(crate) fn cancel_op<T: Cancellable>(&self, id: usize, data: Option<T>) {
        let (ring, index) = self.locate_op(id);
        let mut guard = ring.lock();
        let ctx = &mut *guard;
        let ops = &mut ctx.ops;
        let Some(lifecycle) = ops.get_mut(index) else {
            // The corresponding index doesn't exist anymore, so this Op is already complete.
            return;
        };

        // This Op will be cancelled. Here, we don't remove the lifecycle from the slab to keep
        // uring data alive until the operation completes.

        let cancel_data = data.expect("Data should be present").cancel();
        match mem::replace(lifecycle, Lifecycle::Cancelled(cancel_data)) {
            previous @ (Lifecycle::Submitted | Lifecycle::Waiting(_)) => {
                drop(guard);
                // A waker destructor may cancel another filesystem operation.
                drop(previous);
            }
            // The driver saw the completion, but it was never polled.
            Lifecycle::Completed(cqe) => {
                let cancelled = ops.remove(index);
                // `cancelled` drops after this unlock, as the owner of a write's
                // `Bytes` buffer may cancel another operation from its destructor.
                drop(guard);
                if let Lifecycle::Cancelled(CancelData::Open(_)) = &cancelled {
                    if let Ok(fd) = CqeResult::from(cqe).result {
                        // SAFETY: the successful CQE result provides
                        // a non-negative integer, and the event is
                        // related to an open operation.
                        unsafe { OwnedFd::from_raw_fd(fd as i32) };
                    }
                }
            }
            prev => {
                drop(guard);
                panic!("Unexpected state: {prev:?}");
            }
        };
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
