use crate::io::blocking::Buf;
use crate::io::uring::net::NetOp;
use crate::io::uring::open::Open;
use crate::io::uring::read::Read;
use crate::io::uring::rename::Rename;
use crate::io::uring::ring::RingOp;
use crate::io::uring::utils::ArcFd;
use crate::io::uring::write::Write;

use crate::runtime::io::{PollOp, RegisterResult};
use crate::runtime::Handle;

#[cfg(
    // libc::statx is only supported on these platforms
    // FIXME: Add musl target env when our minimum supported
    // rust version is 1.93. To clarify, statx support is
    // introduced to musl in 1.25 as mentioned officially here:
    // https://musl.libc.org/releases.html.
    // However, rustup target_env building for *-linux-musl
    // uses 1.25 musl on all *-linux-musl platforms starting
    // in 1.93 stable rust version.
    // https://blog.rust-lang.org/2025/12/05/Updating-musl-1.2.5/
    any(target_env = "gnu", target_os = "android")
)]
use crate::io::uring::statx::Statx;
use io_uring::cqueue;
use io_uring::squeue::Entry;
use std::future::Future;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

// This field isn't accessed directly, but it holds cancellation data,
// so `#[allow(dead_code)]` is needed.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum CancelData {
    Open(Open),
    Write(Write),
    Rename(Rename),
    ReadVec(Read<Vec<u8>, OwnedFd>),
    ReadBuf(Read<Buf, ArcFd>),
    #[cfg(
        // libc::statx is only supported on these platforms
        // FIXME: Add musl target env when our minimum supported
        // rust version is 1.93. To clarify, statx support is
        // introduced to musl in 1.25 as mentioned officially here:
        // https://musl.libc.org/releases.html.
        // However, rustup target_env building for *-linux-musl
        // uses 1.25 musl on all *-linux-musl platforms starting
        // in 1.93 stable rust version.
        // https://blog.rust-lang.org/2025/12/05/Updating-musl-1.2.5/
        any(target_env = "gnu", target_os = "android")
    )]
    Statx(Statx),
    /// An op submitted through `tokio::io::uring::Ring`.
    Ring(RingOp),
    /// An op submitted through `tokio::io::uring::NetRing`.
    Net(NetOp),
}

impl CancelData {
    /// Whether the op may wait for a peer for as long as it likes, such as a
    /// receive on a socket. Dropping it then cancels it in the kernel, so that
    /// it doesn't take data meant for a later op, and the driver doesn't wait
    /// for it at shutdown.
    pub(crate) fn cancel_in_kernel(&self) -> bool {
        match self {
            CancelData::Net(op) => op.waits_for_peer(),
            _ => false,
        }
    }

    /// Releases what the kernel gave the op, now that its last completion is
    /// `cqe`: the descriptor an open created, or the buffer a pooled receive
    /// took from its pool.
    pub(crate) fn release(self, cqe: cqueue::Entry) {
        match self {
            CancelData::Open(_) => {
                if let Ok(fd) = CqeResult::from(cqe).result {
                    // SAFETY: the successful CQE result provides
                    // a non-negative integer, and the event is
                    // related to an open operation.
                    drop(unsafe { OwnedFd::from_raw_fd(fd as i32) });
                }
            }
            CancelData::Net(op) => drop(op.complete(cqe.into())),
            _ => {}
        }
    }
}

#[derive(Debug)]
pub(crate) enum Lifecycle {
    /// The operation has been submitted to uring and is currently in-flight
    Submitted,

    /// The submitter is waiting for the completion of the operation
    Waiting(Waker),

    /// The operation posted its result, but the kernel still uses its
    /// resources until it posts a last completion, such as the notification of
    /// a zero-copy send. Holds the waker, and the completion with the result.
    Notifying(Waker, cqueue::Entry),

    /// The submitter no longer has interest in the operation result. The state
    /// must be passed to the driver and held until the operation completes.
    Cancelled(
        // This field isn't accessed directly, but it holds cancellation data,
        // so `#[allow(dead_code)]` is needed.
        #[allow(dead_code)] CancelData,
    ),

    /// The operation has completed. Holds the completion with its result.
    Completed(cqueue::Entry),
}

pub(crate) enum State {
    Initialize(Option<Entry>),
    Polled(usize),
    Complete,
}

pub(crate) struct Op<T: Cancellable> {
    // Handle to the runtime
    handle: Handle,
    // State of this Op
    state: State,
    // Per operation data.
    data: Option<T>,
}

impl<T: Cancellable> Op<T> {
    /// # Safety
    ///
    /// Callers must ensure that parameters of the entry (such as buffer) are valid and will
    /// be valid for the entire duration of the operation, otherwise it may cause memory problems.
    pub(crate) unsafe fn new(entry: Entry, data: T) -> Self {
        let handle = Handle::current();
        Self {
            handle,
            data: Some(data),
            state: State::Initialize(Some(entry)),
        }
    }
    pub(crate) fn take_data(&mut self) -> Option<T> {
        self.data.take()
    }
}

impl<T: Cancellable> Drop for Op<T> {
    fn drop(&mut self) {
        match self.state {
            // We've already dropped this Op.
            State::Complete => (),
            // We will cancel this Op.
            State::Polled(index) => {
                let data = self.take_data();
                let handle = &mut self.handle;
                handle.inner.driver().io().cancel_op(index, data);
            }
            // This Op has not been polled yet.
            // We don't need to do anything here.
            State::Initialize(_) => (),
        }
    }
}

/// A single CQE result
pub(crate) struct CqeResult {
    pub(crate) result: io::Result<u32>,
    /// The `IORING_CQE_F_*` flags of the completion, such as the buffer a
    /// receive picked from a pool.
    pub(crate) flags: u32,
}

impl From<cqueue::Entry> for CqeResult {
    fn from(cqe: cqueue::Entry) -> Self {
        let res = cqe.result();
        let result = if res >= 0 {
            Ok(res as u32)
        } else {
            Err(io::Error::from_raw_os_error(-res))
        };
        CqeResult {
            result,
            flags: cqe.flags(),
        }
    }
}

/// A trait that converts a CQE result into a usable value for each operation.
pub(crate) trait Completable {
    type Output;
    fn complete(self, cqe: CqeResult) -> Self::Output;

    // This is used when you want to terminate an operation with an error.
    //
    // The `Op` type that implements this trait can return the passed error
    // upstream by embedding it in the `Output`.
    fn complete_with_error(self, error: io::Error) -> Self::Output;

    // Like `complete_with_error`, but for an op cancelled after the SQE reached
    // the kernel: its resources stay with the driver and are not returned.
    fn complete_after_cancel(error: io::Error) -> Self::Output;
}

/// Extracts the `CancelData` needed to safely cancel an in-flight io_uring operation.
pub(crate) trait Cancellable {
    fn cancel(self) -> CancelData;
}

impl<T: Cancellable> Unpin for Op<T> {}

impl<T: Cancellable + Completable + Send> Future for Op<T> {
    type Output = T::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        match &mut this.state {
            State::Initialize(entry_opt) => {
                let entry = entry_opt.take().expect("Entry must be present");
                let waker = cx.waker().clone();

                let driver = this.handle.inner.driver().io();
                // SAFETY: entry is valid for the entire duration of the operation
                let result = unsafe { driver.register_op(entry, waker) };

                match result {
                    RegisterResult::Submitted(idx) => this.state = State::Polled(idx),

                    // The kernel never saw the entry, so the resources go back to
                    // the caller with the error.
                    RegisterResult::NotPushed(err) => {
                        let data = this
                            .take_data()
                            .expect("Data must be present on Initialization");

                        this.state = State::Complete;

                        return Poll::Ready(data.complete_with_error(err));
                    }

                    // The kernel may have seen the entry, so cancel to keep the
                    // resources alive until completion instead of returning them.
                    RegisterResult::Pushed { index, error } => {
                        let data = this
                            .take_data()
                            .expect("Data must be present on Initialization");

                        this.handle.inner.driver().io().cancel_op(index, Some(data));

                        this.state = State::Complete;

                        return Poll::Ready(T::complete_after_cancel(error));
                    }
                };

                Poll::Pending
            }

            State::Polled(idx) => {
                let driver = this.handle.inner.driver().io();
                let mut ctx = driver.get_uring().lock();

                match ctx.poll_op(*idx, cx.waker()) {
                    PollOp::Pending(replaced) => {
                        // Drop the replaced waker after the lock is released,
                        // as its destructor may cancel another op, which
                        // locks the driver again.
                        drop(ctx);
                        drop(replaced);
                        Poll::Pending
                    }

                    PollOp::Ready(cqe) => {
                        this.state = State::Complete;

                        drop(ctx);

                        let data = this
                            .take_data()
                            .expect("Data must be present on completion");
                        Poll::Ready(data.complete(cqe.into()))
                    }
                }
            }

            State::Complete => {
                panic!("Future polled after completion");
            }
        }
    }
}
