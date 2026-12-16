use io_uring::{cqueue, opcode, squeue::Entry, IoUring, Probe};
use mio::unix::SourceFd;
use slab::Slab;

use crate::runtime::driver::op::{Cancellable, Lifecycle};
use crate::{io::Interest, loom::sync::Mutex};

use super::{Handle, TOKEN_WAKEUP};

use std::os::fd::AsRawFd;
use std::{io, mem, task::Waker};

const DEFAULT_RING_SIZE: u32 = 256;

/// The user data of a request to cancel an op. Slab indices never reach it, so
/// its completions are told apart from those of ops, and skipped.
const CANCEL_USER_DATA: u64 = u64::MAX;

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

/// Outcome of registering an op with the io_uring.
pub(crate) enum RegisterResult {
    /// In-flight at this slab index.
    Submitted(usize),

    /// Submit failed before reaching the kernel; the slot was removed.
    NotPushed(io::Error),

    /// Submit failed after reaching the kernel; the slot is kept and the caller
    /// must cancel it to keep its resources alive until completion.
    Pushed { index: usize, error: io::Error },
}

/// Outcome of polling an op with [`UringContext::poll_op`].
pub(crate) enum PollOp {
    /// The op completed, and its slot was removed.
    Ready(cqueue::Entry),

    /// The op is still in flight, and wakes the waker given to `poll_op` when
    /// it completes.
    ///
    /// Holds the waker that was replaced, if any. Drop it only after releasing
    /// the lock, as its destructor may cancel another op, which locks the
    /// driver again.
    Pending(Option<Waker>),
}

pub(crate) struct UringContext {
    pub(crate) uring: Option<io_uring::IoUring>,
    pub(crate) ops: slab::Slab<Lifecycle>,
}

impl UringContext {
    pub(crate) fn new() -> Self {
        Self {
            ops: Slab::new(),
            uring: None,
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
            // The completion of a request to cancel an op. The op posts its own.
            if cqe.user_data() == CANCEL_USER_DATA {
                continue;
            }
            let idx = cqe.user_data() as usize;
            // The kernel posts another completion for this op, and uses its
            // resources until then.
            let more = cqueue::more(cqe.flags());

            match ops.get_mut(idx) {
                Some(lifecycle @ (Lifecycle::Waiting(_) | Lifecycle::Notifying(..))) => {
                    let (waker, cqe) = match mem::replace(lifecycle, Lifecycle::Submitted) {
                        Lifecycle::Waiting(waker) => (waker, cqe),
                        // The first completion has the result. The later ones
                        // only say whether the kernel is done.
                        Lifecycle::Notifying(waker, first) => (waker, first),
                        _ => unreachable!(),
                    };
                    if more {
                        *lifecycle = Lifecycle::Notifying(waker, cqe);
                    } else {
                        *lifecycle = Lifecycle::Completed(cqe);
                        waker.wake();
                    }
                }
                Some(Lifecycle::Cancelled(_)) => {
                    // Op future was cancelled, so we discard the result, once
                    // the kernel is done with the op's resources.
                    if !more {
                        let Lifecycle::Cancelled(data) = ops.remove(idx) else {
                            unreachable!()
                        };
                        data.release(cqe);
                    }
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

    /// Pushes a request to cancel the op at `index`, which the next submission
    /// submits. Returns whether it was pushed.
    fn push_cancel(&mut self, index: usize) -> bool {
        let entry = opcode::AsyncCancel::new(index as u64)
            .build()
            .user_data(CANCEL_USER_DATA);

        loop {
            // SAFETY: the entry uses no memory.
            if unsafe { self.ring_mut().submission().push(&entry) }.is_ok() {
                return true;
            }
            // The submission queue is full, so flush it to make room.
            if self.submit().is_err() {
                return false;
            }
        }
    }

    /// Takes the completion of the op at `index`, or makes `waker` its waker
    /// if it is still in flight.
    pub(crate) fn poll_op(&mut self, index: usize, waker: &Waker) -> PollOp {
        let lifecycle = self.ops.get_mut(index).expect("Lifecycle must be present");

        let (prev, first) = match mem::replace(lifecycle, Lifecycle::Submitted) {
            Lifecycle::Completed(cqe) => {
                self.ops.remove(index);
                return PollOp::Ready(cqe);
            }

            Lifecycle::Waiting(prev) => (prev, None),

            Lifecycle::Notifying(prev, first) => (prev, Some(first)),

            Lifecycle::Submitted => {
                unreachable!("Submitted lifecycle should never be seen here");
            }

            Lifecycle::Cancelled(_) => {
                unreachable!("Cancelled lifecycle should never be seen here");
            }
        };

        // Only replace the stored waker if it wouldn't wake the new one
        let (waker, replaced) = if prev.will_wake(waker) {
            (prev, None)
        } else {
            (waker.clone(), Some(prev))
        };
        *lifecycle = match first {
            None => Lifecycle::Waiting(waker),
            Some(first) => Lifecycle::Notifying(waker, first),
        };
        PollOp::Pending(replaced)
    }
}

/// Drop the driver, cancelling any in-progress ops and waiting for them to terminate.
impl Drop for UringContext {
    fn drop(&mut self) {
        if self.uring.is_none() {
            // Uring is not initialized or not supported.
            return;
        }

        // The ops that wait for a peer may never complete on their own. They
        // were asked to cancel when their futures were dropped, but that is
        // best effort, so ask again before waiting for them.
        let waiting: Vec<usize> = self
            .ops
            .iter()
            .filter(|(_, lifecycle)| {
                matches!(lifecycle, Lifecycle::Cancelled(data) if data.cancel_in_kernel())
            })
            .map(|(index, _)| index)
            .collect();
        for index in waiting {
            self.push_cancel(index);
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
                // Skip the completions of cancel requests, and keep the ops
                // the kernel still uses.
                if cqe.user_data() == CANCEL_USER_DATA || cqueue::more(cqe.flags()) {
                    continue;
                }

                if let Some(Lifecycle::Cancelled(data)) = ops.try_remove(cqe.user_data() as usize) {
                    data.release(cqe);
                }
            }
        }
    }
}

impl Handle {
    pub(crate) fn get_uring(&self) -> &Mutex<UringContext> {
        &self.uring_context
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
            .get_or_try_init(|| async { self.init_probe() })
            .await?;

        Ok(probe
            .as_ref()
            .is_some_and(|probe| probe.is_supported(opcode)))
    }

    /// Initializes the io_uring context now if it isn't yet, and returns
    /// whether io_uring is supported.
    ///
    /// Unlike `check_and_init`, it doesn't wait for a task that is
    /// initializing the context: it initializes it too, which is safe, as
    /// `try_init` stores one ring.
    pub(crate) fn init_uring_now(&self) -> io::Result<bool> {
        if let Some(probe) = self.uring_probe.get() {
            return Ok(probe.is_some());
        }

        let probe = self.init_probe()?;
        let supported = probe.is_some();
        // If a task is initializing the probe, it stores the same result.
        let _ = self.uring_probe.set(probe);
        Ok(supported)
    }

    /// Initializes the io_uring context, and returns its probe, or `None` if
    /// the system doesn't support io_uring.
    fn init_probe(&self) -> io::Result<Option<Probe>> {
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
    pub(crate) unsafe fn register_op(&self, entry: Entry, waker: Waker) -> RegisterResult {
        assert!(self.uring_probe.initialized());

        // Uring is initialized.

        let mut guard = self.get_uring().lock();
        let ctx = &mut *guard;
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
            if let Err(e) = submit_before_push(ctx) {
                return RegisterResult::NotPushed(e);
            }
        }

        // Ensure that the completion queue is not full before submitting the entry.
        while ctx.ring_mut().completion().is_full() {
            ctx.dispatch_completions();
        }

        // Note: For now, we submit the entry immediately without utilizing batching.
        //
        // `entry` is now pushed, so the kernel may already own the buffer it
        // points at. Keep the slot on a submit error: dropping it would let the
        // `Op` free the buffer while it is still in use.
        if let Err(e) = ctx.submit() {
            return RegisterResult::Pushed { index, error: e };
        }

        RegisterResult::Submitted(index)
    }

    /// Register several operations with the io_uring and submit them together.
    ///
    /// When `linked` is true the entries form a chain. A link only reaches the
    /// next entry in the submission queue, so the whole chain is pushed back to
    /// back. Otherwise the entries are pushed as far as there is room, flushing
    /// the queue in between, so a batch can hold more entries than the queue.
    ///
    /// Entries are pushed in order, and `pushed` is called with the slab index
    /// of each one right after it is pushed. On error, the entries passed to
    /// `pushed` may have reached the kernel, so the caller must cancel them to
    /// keep their resources alive until completion. The other entries never
    /// reached the queue.
    ///
    /// # Safety
    ///
    /// The same as for [`Handle::register_op`], for every entry.
    pub(crate) unsafe fn register_ops(
        &self,
        mut entries: impl ExactSizeIterator<Item = Entry>,
        linked: bool,
        waker: &Waker,
        mut pushed: impl FnMut(usize),
    ) -> io::Result<()> {
        let mut guard = self.get_uring().lock();
        let ctx = &mut *guard;

        if linked && entries.len() > ctx.ring_mut().submission().capacity() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "linked operations don't fit in the io_uring submission queue",
            ));
        }

        while entries.len() > 0 {
            let room = {
                let sq = ctx.ring_mut().submission();
                sq.capacity() - sq.len()
            };

            // A chain must fit in one piece. A batch only needs room for one entry.
            let needed = if linked { entries.len() } else { 1 };
            if room < needed {
                // Flush the queue to the kernel to make room.
                ctx.submit()?;
                continue;
            }

            let UringContext { uring, ops } = &mut *ctx;
            let mut sq = uring
                .as_mut()
                .expect("io_uring not initialized")
                .submission();
            for entry in entries.by_ref().take(room) {
                // The slot is filled only once the entry is pushed, so nothing
                // between the two can leave a slot without an entry.
                let waker = waker.clone();
                let slot = ops.vacant_entry();
                let index = slot.key();
                // SAFETY: the queue has room for this entry, and the caller keeps
                // its parameters valid for the entire duration of the operation.
                unsafe { sq.push(&entry.user_data(index as u64)) }
                    .expect("the submission queue has room");
                slot.insert(Lifecycle::Waiting(waker));
                pushed(index);
            }
        }

        // Ensure that the completion queue is not full before submitting the entries.
        while ctx.ring_mut().completion().is_full() {
            ctx.dispatch_completions();
        }

        // The entries are pushed, so the kernel may already own the memory they
        // point at. The caller keeps the slots on a submit error, as
        // `register_op` does.
        ctx.submit()
    }

    pub(crate) fn cancel_op<T: Cancellable>(&self, index: usize, data: Option<T>) {
        let data = data.expect("Data should be present");
        self.cancel_ops([(index, data)]);
    }

    /// Cancels each op at its slab index, keeping its data alive until it
    /// completes. Asks the kernel to cancel the ops that wait for a peer, and
    /// submits those requests together.
    pub(crate) fn cancel_ops<T: Cancellable>(&self, ops: impl IntoIterator<Item = (usize, T)>) {
        let mut guard = self.get_uring().lock();
        let ctx = &mut *guard;
        let mut pushed = false;

        for (index, data) in ops {
            let Some(lifecycle) = ctx.ops.get_mut(index) else {
                // The corresponding index doesn't exist anymore, so this Op is already complete.
                continue;
            };

            // This Op will be cancelled. Here, we don't remove the lifecycle from the slab to keep
            // uring data alive until the operation completes.

            let cancel_data = data.cancel();
            let in_kernel = cancel_data.cancel_in_kernel();
            match mem::replace(lifecycle, Lifecycle::Cancelled(cancel_data)) {
                Lifecycle::Submitted | Lifecycle::Waiting(_) => {
                    if in_kernel {
                        pushed |= ctx.push_cancel(index);
                    }
                }
                // The op has its result, and only waits for the kernel to be
                // done with its resources, so there is nothing to cancel.
                Lifecycle::Notifying(..) => (),
                // The driver saw the completion, but it was never polled.
                Lifecycle::Completed(cqe) => {
                    // We can safely remove the entry from the slab, as it has already been completed.
                    let Lifecycle::Cancelled(data) = ctx.ops.remove(index) else {
                        unreachable!()
                    };
                    data.release(cqe);
                }
                prev => panic!("Unexpected state: {prev:?}"),
            };
        }

        if pushed {
            // Ensure that the completion queue is not full before submitting.
            while ctx.ring_mut().completion().is_full() {
                ctx.dispatch_completions();
            }
            // Cancelling is best effort: if it fails, the ops complete on their own.
            let _ = ctx.submit();
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
