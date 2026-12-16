# io_uring `NetRing`: the `BufPool` mutex, and owned buffers lent to the kernel

Branch: `daksh14/ring-net-data-structure` · 2026-12-16

## 1. Why `Pool` uses a `Mutex`

The mutex isn't really there for interior mutability. `IoUringBufRing` (crate
`io_uring_buf_ring` 0.2.3) already does its own interior mutability: it has
`&self` methods built on `UnsafeCell`, and it declares itself `Sync`
(`unsafe impl<B: Buffer + Sync> Sync for IoUringBufRing<B>`). So `Arc<Pool>`
would compile without the lock. The lock is there to stop two threads using the
ring at once:

- **Returning a buffer is three separate steps.** `PoolBuf::drop` → `give_back`
  → the crate's `release_borrowed_buffer`, which reads `tail`, writes the ring
  entry at `tail`, then increments `tail`.
  - If two `PoolBuf`s are dropped on two worker threads at once, both write the
    same slot and `tail` moves by 2.
  - The second slot then holds an old entry from the previous lap, so the
    kernel can pick a buffer that a live `PoolBuf` still holds and write into
    it while you're reading it. One buffer also drops out of the ring for good.
- **`get_buf(&self)` creates a `&mut` to the whole buffer table**
  (`&mut (*self.bufs.get())`). Two threads in `take`/`give_back` at once create
  two `&mut` to the same data, which is undefined behaviour even for different
  buffer ids.
- **The callers really do run on different threads.** `take` runs in
  `NetOp::complete`, either on the thread polling `NetSubmit` or on the driver
  for cancelled ops. `give_back` runs wherever a `PoolBuf` is dropped, and
  `PoolBuf` is `Send + Sync`.

The crate's `Sync` claim is therefore unsound, and is worth an upstream issue.

**Recommendation:** keep the lock. The work inside it is tiny and makes no
syscalls. To remove it later, `PoolBuf::drop` could push its buffer id onto a
lock-free queue and let the driver write returned ids into the ring each turn.
The driver already holds its own lock, so it would be the ring's only writer.
The cost is that buffers come back one turn later, so a small pool runs out
(`ENOBUFS`) sooner.

## 2. The buffer type: what a buffer is vs. the kernel holding it

Goal: take ownership of the caller's buffer, give the kernel a pointer to it in
the SQE, touch it neither for reading nor writing until the CQE, then give the
owned buffer back.

The design separates two things: a trait for *what a buffer is* (implemented
per type), and one type for *the kernel holding a buffer*.

```rust
/// Owned bytes the kernel can read (send/write).
/// Safety: the bytes stay put and valid when the value moves; moving it doesn't
/// claim exclusive access to them; nothing writes them unless the owner has `&mut`.
pub unsafe trait IoBuf: Send + 'static {
    fn as_bytes(&self) -> &[u8];
}

/// Owned bytes with spare capacity the kernel can write (recv/read).
pub unsafe trait IoBufMut: IoBuf {
    fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>]; // never reallocates
    unsafe fn advance_mut(&mut self, n: usize);
}

pub enum Reads {}
pub enum Writes {}

/// A buffer while the kernel has it. No Deref, no AsRef, no getter.
pub struct Lent<B, A> {
    buf: ManuallyDrop<B>, // dropped without `Last` => leaked, never freed
    len: u32,
    _access: PhantomData<A>,
}
impl<B: IoBuf>    Lent<B, Reads>  { fn new(buf: B) -> (Self, *const u8, u32); fn give_back(self, &Last) -> B; }
impl<B: IoBufMut> Lent<B, Writes> { fn new(buf: B) -> (Self, *mut u8, u32);   fn give_back(self, &Last) -> B; } // appends n bytes
impl<B, A>        Lent<B, A>      { unsafe fn reclaim(self) -> B; } // the operation was never submitted

/// Proof the kernel is done. Only the driver creates one, from the final CQE (no F_MORE flag).
pub struct Last { result: io::Result<u32> }
```

How this gives the guarantees we want:

- **The pointer only exists once you've given up the buffer.** `Lent::new`
  takes the buffer by value and returns the raw pointer in the same call.
  There's never a moment where the caller holds the buffer and the kernel holds
  its pointer.
- **No access while the kernel has it.** `Lent` hands out neither `&` nor
  `&mut`. The only way out is `give_back(&Last)`, and only the driver can create
  a `Last`.
- **Zero-copy sends are covered.** The driver creates `Last` only for the final
  CQE, so a zero-copy send can't return its buffer on the first CQE, before the
  kernel's "done" notification.
- **Direction is in the type.** Only `Writes` appends the received byte count
  when it gives the buffer back, so a send can't mark uninitialized bytes as
  data.
- **Dropping it early leaks instead of freeing.** Any path that drops a `Lent`
  without `Last` leaks the buffer rather than freeing memory the kernel might
  still write.
- **Sends work with shared buffers.** A send only needs `&self`, so `Bytes`
  with other clones still reading, `&'static [u8]` and `PoolBuf` all work. A
  receive needs `&mut` exactly once, to get the pointer from
  `spare_capacity_mut()`. A pointer from `deref_mut().as_mut_ptr()` would only
  cover `len` bytes, not the spare capacity the kernel writes into.

## 3. Tested under Miri

The prototype's tests use a thread as a fake kernel. It reads or writes through
the pointer while the `Lent` is moved into a `Vec`, through a function and
across threads. Joining the thread stands in for the CQE.

- **Native, Stacked Borrows and Tree Borrows:** all 7 tests pass, for
  `Vec<u8>`, `BytesMut` (sharing its allocation with another handle), `Bytes`
  (with a clone reading at the same time) and the reclaim path.
- **`Box<[u8]>`:** Miri rejects it:

  ```
  error: Undefined Behavior: attempting a write access using <140806> at alloc44352[0x0],
         but that tag does not exist in the borrow stack for this location
  help: <140806> was created by a SharedReadWrite retag at offsets [0x0..0x10]
  help: <140806> was later invalidated at offsets [0x0..0x10] by a Unique retag
  ```

  Moving a `Box` claims exclusive access to its bytes, which invalidates the
  kernel's pointer. That's why the `IoBuf` contract excludes `Box`; converting
  with `Vec::from(boxed)` costs nothing. The same sequence of events with a
  `Vec` passes.

Commands used (from the prototype crate):

```sh
cargo test
cargo +nightly miri test --test kernel_sim
MIRIFLAGS="-Zmiri-tree-borrows" cargo +nightly miri test --test kernel_sim
cargo +nightly miri test --test kernel_sim -- --ignored box_breaks_the_contract
```

The full prototype is in the appendices below.

## 4. Fitting it into `net.rs`

```rust
pub(crate) enum NetOp {
    Send   { fd: ArcFd, buf: Lent<NetBuf, Reads> },
    SendZc { fd: ArcFd, buf: Lent<NetBuf, Reads> },
    Recv   { fd: ArcFd, buf: Lent<Vec<u8>, Writes> },
    RecvPooled { fd: ArcFd, pool: Arc<Pool> },
    Nop,
}

let (buf, ptr, len) = Lent::<_, Reads>::new(buf.into()); // replaces send_len
let entry = opcode::Send::new(types::Fd(fd.as_raw_fd()), ptr, len).flags(SEND_FLAGS).build();
```

`NetBuf` implements `IoBuf` by forwarding to its variants. Four things in the
existing code would have to change:

1. **The driver creates `Last`** at the point where it moves a lifecycle to
   `Completed`. It already keeps the first CQE in `Notifying` until the final
   one arrives. `Completable::complete` would then take `Last` instead of a
   `CqeResult`, which anyone can build with `From`.
2. **`complete_with_error` becomes the "never submitted" path that calls
   `reclaim`.** That's true for its two callers today, `Batch::fail` and the
   not-yet-pushed operations in `InFlight::abort`, but the requirement should be
   written down, or the method made `unsafe fn`.
3. **`InFlight::drop` would leak buffers as written.** It drops operations that
   completed but were never collected, and its `zip` silently drops operations
   that were never pushed. With leak-on-drop, both cases leak, so they need to
   go through `complete` / `complete_with_error`.
4. **`ReadBuffer` in `read.rs` is already half of this.** `IoBufMut` can replace
   it, and `IoBuf` can replace `OwnedBuf` for writes, so `Ring` and `NetRing`
   share one buffer type.

## 5. Next steps

- Wire `Lent` / `IoBuf` / `IoBufMut` / `Last` into `net.rs` and the driver,
  with the four changes above.
- Run the `uring_net` tests in the Lima VM.
- Open an issue on `io_uring_buf_ring` about its `Sync` impl.

## Appendix A: prototype `src/lib.rs`

Prototype crate `Cargo.toml`:

```toml
[package]
name = "lent"
version = "0.1.0"
edition = "2021"

[dependencies]
bytes = "1"
```

```rust
//! Prototype: owned buffers that the kernel uses for one io_uring operation.
//!
//! The caller hands over a buffer. [`Lent`] keeps it, and gives the entry a
//! raw pointer to its bytes, but offers no way to reach them: no `Deref`, no
//! `AsRef`, no getter. Only the operation's [`Last`] completion gives the
//! buffer back.

use std::io;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};

/// Owned bytes the kernel can read, for a send or a write.
///
/// # Safety
///
/// - `as_bytes` returns the same slice every time, until the value is
///   accessed through `&mut`.
/// - Moving the value doesn't move the bytes, invalidate pointers to them, or
///   assert exclusive access to them. A heap allocation held through a raw
///   pointer qualifies, as in `Vec<u8>`, `Bytes` or `BytesMut`. An inline array
///   doesn't, and neither does `Box<[u8]>`, whose moves assert uniqueness.
/// - Nothing writes the bytes until the value is accessed through `&mut`.
///   Other readers are fine, as the kernel only reads.
pub unsafe trait IoBuf: Send + 'static {
    fn as_bytes(&self) -> &[u8];
}

/// Owned bytes with spare capacity that the kernel can write, for a receive or
/// a read.
///
/// # Safety
///
/// As for [`IoBuf`], and:
///
/// - `spare_mut` returns the same memory every time, and never reallocates,
///   unlike `BufMut::chunk_mut` on a `Vec`.
/// - Nothing reads or writes the spare capacity until the value is accessed
///   through `&mut`.
/// - `advance_mut(n)` appends the first `n` bytes of the spare capacity to
///   `as_bytes`.
pub unsafe trait IoBufMut: IoBuf {
    fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>];

    /// # Safety
    ///
    /// The first `n` bytes of `spare_mut` are initialized.
    unsafe fn advance_mut(&mut self, n: usize);
}

// SAFETY: the bytes are on the heap, behind a raw pointer.
unsafe impl IoBuf for Vec<u8> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}

// SAFETY: as above, and `spare_capacity_mut` doesn't reallocate.
unsafe impl IoBufMut for Vec<u8> {
    fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        self.spare_capacity_mut()
    }

    unsafe fn advance_mut(&mut self, n: usize) {
        unsafe { self.set_len(self.len() + n) };
    }
}

// SAFETY: the bytes are shared and immutable, so other handles only read them.
unsafe impl IoBuf for bytes::Bytes {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}

// SAFETY: a `BytesMut` owns its range of the allocation, including its spare
// capacity. Other handles to the allocation own other ranges.
unsafe impl IoBuf for bytes::BytesMut {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}

// SAFETY: as above.
unsafe impl IoBufMut for bytes::BytesMut {
    fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        self.spare_capacity_mut()
    }

    unsafe fn advance_mut(&mut self, n: usize) {
        unsafe { self.set_len(self.len() + n) };
    }
}

// SAFETY: static and immutable.
unsafe impl IoBuf for &'static [u8] {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}

/// The kernel reads the lent buffer.
pub enum Reads {}

/// The kernel writes into the spare capacity of the lent buffer.
pub enum Writes {}

/// A buffer in the kernel's custody, from when the entry that uses it is
/// built until the operation's last completion.
///
/// It owns the buffer but offers no access to it. It gives the buffer back
/// only for the operation's [`Last`] completion, or through [`reclaim`] if the
/// entry never reached the kernel. Dropped in any other way, it leaks the
/// buffer, because the kernel may still use its memory.
///
/// `A` says what the kernel does with the buffer, so only a buffer lent for
/// writing can be given back with bytes appended.
///
/// [`reclaim`]: Lent::reclaim
pub struct Lent<B, A> {
    buf: ManuallyDrop<B>,
    /// The most bytes the kernel may write. Unused for reads.
    len: u32,
    _access: PhantomData<A>,
}

impl<B: IoBuf> Lent<B, Reads> {
    /// Lends `buf` for the kernel to read. Returns the address and length to
    /// put in the entry. A buffer longer than `u32::MAX` bytes lends only that
    /// many.
    pub fn new(buf: B) -> (Self, *const u8, u32) {
        let bytes = buf.as_bytes();
        let (ptr, len) = (bytes.as_ptr(), clamp(bytes.len()));
        (Lent::wrap(buf, len), ptr, len)
    }

    /// Gives the buffer back, now that the kernel is done with it.
    pub fn give_back(self, _last: &Last) -> B {
        self.into_inner()
    }
}

impl<B: IoBufMut> Lent<B, Writes> {
    /// Lends the spare capacity of `buf` for the kernel to write into. Returns
    /// the address and length to put in the entry.
    pub fn new(mut buf: B) -> (Self, *mut u8, u32) {
        let spare = buf.spare_mut();
        let (ptr, len) = (spare.as_mut_ptr().cast::<u8>(), clamp(spare.len()));
        (Lent::wrap(buf, len), ptr, len)
    }

    /// Gives the buffer back, now that the kernel is done with it, with the
    /// bytes it wrote appended.
    pub fn give_back(self, last: &Last) -> B {
        let len = self.len;
        let mut buf = self.into_inner();
        if let Ok(n) = last.result {
            assert!(n <= len, "the kernel wrote more bytes than it was lent");
            // SAFETY: the kernel wrote `n` bytes at the start of the spare
            // capacity, and no longer touches them.
            unsafe { buf.advance_mut(n as usize) };
        }
        buf
    }
}

impl<B, A> Lent<B, A> {
    fn wrap(buf: B, len: u32) -> Self {
        Lent {
            buf: ManuallyDrop::new(buf),
            len,
            _access: PhantomData,
        }
    }

    /// Gives the buffer back unchanged.
    ///
    /// # Safety
    ///
    /// The entry that uses the buffer never reached the kernel.
    pub unsafe fn reclaim(self) -> B {
        self.into_inner()
    }

    fn into_inner(self) -> B {
        ManuallyDrop::into_inner(self.buf)
    }
}

/// The last completion of an operation: after it, the kernel no longer
/// touches the operation's resources.
///
/// For an operation with several completions, such as a zero-copy send, it
/// holds the result of the first one.
pub struct Last {
    result: io::Result<u32>,
}

impl Last {
    /// # Safety
    ///
    /// The kernel posted the operation's last completion: one without
    /// `IORING_CQE_F_MORE`. `res` is the operation's result.
    pub unsafe fn new(res: i32) -> Last {
        let result = if res >= 0 {
            Ok(res as u32)
        } else {
            Err(io::Error::from_raw_os_error(-res))
        };
        Last { result }
    }

    pub fn result(&self) -> &io::Result<u32> {
        &self.result
    }
}

fn clamp(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}
```

## Appendix B: prototype `tests/kernel_sim.rs`

```rust
//! A thread plays the kernel: it reads or writes through the raw pointer of
//! the entry while the `Lent` moves around, and joining it is the CQE.

use bytes::{Bytes, BytesMut};
use lent::{IoBuf, IoBufMut, Last, Lent, Reads, Writes};
use std::hint::black_box;
use std::mem::MaybeUninit;
use std::sync::{mpsc, Arc, Barrier};
use std::thread::{self, JoinHandle};

struct Ptr(*mut u8);
// SAFETY: test only, the pointer goes to the fake kernel.
unsafe impl Send for Ptr {}

/// Starts a receive: after `go`, writes `data` at `ptr`, like the kernel would.
fn kernel_recv(ptr: *mut u8, len: u32, data: &'static [u8], go: Arc<Barrier>) -> JoinHandle<i32> {
    let ptr = Ptr(ptr);
    thread::spawn(move || {
        let ptr = ptr;
        go.wait();
        let n = data.len().min(len as usize);
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.0, n) };
        n as i32
    })
}

/// Starts a send: after `go`, reads `len` bytes at `ptr`.
fn kernel_send(ptr: *const u8, len: u32, go: Arc<Barrier>) -> JoinHandle<(i32, Vec<u8>)> {
    let ptr = Ptr(ptr.cast_mut());
    thread::spawn(move || {
        let ptr = ptr;
        go.wait();
        let sent = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) }.to_vec();
        (len as i32, sent)
    })
}

/// Moves the op the way the driver does: into a batch, through a function, to
/// another thread, and back.
#[inline(never)]
fn shuffle<T: Send + 'static>(op: T) -> T {
    let batch = vec![black_box(op)];
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(batch).unwrap()).join().unwrap();
    let mut batch = rx.recv().unwrap();
    black_box(batch.pop().unwrap())
}

fn recv_into<B: IoBufMut>(buf: B) -> B {
    let go = Arc::new(Barrier::new(2));
    let (lent, ptr, len) = Lent::<B, Writes>::new(buf);
    let kernel = kernel_recv(ptr, len, b"world", go.clone());
    // The op moves while the kernel writes.
    go.wait();
    let lent = shuffle(lent);
    let res = kernel.join().unwrap();
    // SAFETY: the thread is joined, so the fake kernel is done.
    lent.give_back(&unsafe { Last::new(res) })
}

#[test]
fn recv_vec() {
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(b"hello ");
    let buf = recv_into(buf);
    assert_eq!(buf, b"hello world");
}

#[test]
fn recv_bytes_mut() {
    let mut buf = BytesMut::with_capacity(32);
    buf.extend_from_slice(b"hello ");
    // Another handle to the same allocation, owning another range.
    let other = buf.split_off(16);
    let buf = recv_into(buf);
    assert_eq!(&buf[..], b"hello world");
    drop(other);
}

#[test]
fn recv_capped_by_spare_capacity() {
    let mut buf = Vec::with_capacity(8);
    buf.extend_from_slice(b"hello ");
    let buf = recv_into(buf);
    // Only 2 bytes of spare capacity were lent.
    assert_eq!(buf, b"hello wo");
}

#[test]
fn send_bytes_while_a_clone_reads() {
    let go = Arc::new(Barrier::new(2));
    let data = Bytes::from(b"ping".to_vec());
    let reader = data.clone();
    let (lent, ptr, len) = Lent::<Bytes, Reads>::new(data);
    let kernel = kernel_send(ptr, len, go.clone());
    go.wait();
    // Reading through another handle while the kernel reads is fine.
    assert_eq!(&reader[..], b"ping");
    let lent = shuffle(lent);
    let (res, sent) = kernel.join().unwrap();
    let data = lent.give_back(&unsafe { Last::new(res) });
    assert_eq!(sent, b"ping");
    assert_eq!(&data[..], b"ping");
}

#[test]
fn reclaim_unsubmitted() {
    let (lent, _, _) = Lent::<Vec<u8>, Reads>::new(b"never sent".to_vec());
    // SAFETY: the entry was never pushed.
    let buf = unsafe { lent.reclaim() };
    assert_eq!(buf, b"never sent");
}

#[test]
fn failed_recv_appends_nothing() {
    let (lent, _, _) = Lent::<Vec<u8>, Writes>::new(Vec::with_capacity(8));
    let buf = lent.give_back(&unsafe { Last::new(-libc_econnreset()) });
    assert!(buf.is_empty());
}

fn libc_econnreset() -> i32 {
    104
}

/// A buffer that breaks the contract of `IoBuf`: a move of a `Box` asserts
/// unique access to its bytes, which the kernel is writing.
struct BoxBuf {
    bytes: Box<[MaybeUninit<u8>]>,
    len: usize,
}

// SAFETY: it isn't safe: this impl is here to show that Miri rejects it.
unsafe impl IoBuf for BoxBuf {
    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bytes.as_ptr().cast(), self.len) }
    }
}

// SAFETY: see above.
unsafe impl IoBufMut for BoxBuf {
    fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        &mut self.bytes[self.len..]
    }

    unsafe fn advance_mut(&mut self, n: usize) {
        self.len += n;
    }
}

/// Run with `cargo miri test -- --ignored box_breaks_the_contract` to see
/// Miri reject a `Box` the kernel writes into.
#[test]
#[ignore]
fn box_breaks_the_contract() {
    let buf = BoxBuf {
        bytes: vec![MaybeUninit::uninit(); 16].into_boxed_slice(),
        len: 0,
    };
    let go = Arc::new(Barrier::new(2));
    let (lent, ptr, len) = Lent::<BoxBuf, Writes>::new(buf);
    // Moved before the kernel writes: the move retags the `Box`.
    let lent = shuffle(lent);
    let kernel = kernel_recv(ptr, len, b"world", go.clone());
    go.wait();
    let res = kernel.join().unwrap();
    let buf = lent.give_back(&unsafe { Last::new(res) });
    assert_eq!(buf.as_bytes(), b"world");
}

/// The same order of events as `box_breaks_the_contract`, with a `Vec`.
#[test]
fn vec_moved_before_kernel_writes() {
    let go = Arc::new(Barrier::new(2));
    let (lent, ptr, len) = Lent::<Vec<u8>, Writes>::new(Vec::with_capacity(16));
    let lent = shuffle(lent);
    let kernel = kernel_recv(ptr, len, b"world", go.clone());
    go.wait();
    let res = kernel.join().unwrap();
    let buf = lent.give_back(&unsafe { Last::new(res) });
    assert_eq!(buf, b"world");
}
```
