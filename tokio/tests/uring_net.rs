//! Tests for `tokio::io::uring::NetRing` and `tokio::io::uring::BufPool`.

#![cfg(all(
    tokio_unstable,
    feature = "io-uring",
    feature = "full",
    target_os = "linux"
))]

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;
use tokio::io::uring::{BufPool, NetBuf, NetRing};
use tokio::time::timeout;
use tokio_test::task;

type Completion = (io::Result<usize>, Option<NetBuf>);

/// Long enough for anything that should complete, so that a regression fails
/// rather than hangs.
const PATIENCE: Duration = Duration::from_secs(10);

/// A new ring, or `None` where the current runtime can't use io_uring.
async fn ring() -> Option<NetRing> {
    let mut ring = NetRing::new();
    let [(res, _)] = completions(ring.nop().submit().await);
    match res {
        Ok(_) => Some(ring),
        Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// A new pool, or `None` where the kernel doesn't support buffer rings.
fn pool(count: u16, size: usize) -> Option<BufPool> {
    match BufPool::new(count, size) {
        Ok(pool) => Some(pool),
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => None,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// `true` if `res` failed because the kernel doesn't support zero-copy sends.
fn no_zero_copy(res: &io::Result<usize>) -> bool {
    matches!(res, Err(e) if e.raw_os_error() == Some(libc::EINVAL))
}

/// The completions of a submission of `N` operations.
fn completions<const N: usize>(done: Vec<Completion>) -> [Completion; N] {
    done.try_into().expect("one completion per operation")
}

/// A connected pair of TCP sockets on the loopback interface.
fn tcp_pair() -> (Arc<TcpStream>, Arc<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    (Arc::new(client), Arc::new(server))
}

/// A connected pair of UDP sockets on the loopback interface.
fn udp_pair() -> (Arc<UdpSocket>, Arc<UdpSocket>) {
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    a.connect(b.local_addr().unwrap()).unwrap();
    b.connect(a.local_addr().unwrap()).unwrap();
    (Arc::new(a), Arc::new(b))
}

/// Blocks until `stream` has data to read.
fn wait_for_data(stream: &TcpStream) {
    stream.peek(&mut [0]).unwrap();
}

fn os_error<T: std::fmt::Debug>(res: io::Result<T>) -> i32 {
    res.unwrap_err().raw_os_error().unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn submit_fails_without_io_uring() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (a, _b) = tcp_pair();

    let [(sent, buf)] = completions(rt.block_on(NetRing::new().send(a, b"kept".to_vec()).submit()));

    assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::Unsupported);
    assert_eq!(&buf.unwrap()[..], b"kept");
}

#[tokio::test]
async fn send_then_recv() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();

    let [(sent, buf)] = completions(ring.send(a, b"hello".to_vec()).submit().await);
    assert_eq!(sent.unwrap(), 5);
    assert_eq!(&buf.unwrap()[..], b"hello");

    let [(received, buf)] = completions(ring.recv(b, Vec::with_capacity(16)).submit().await);
    assert_eq!(received.unwrap(), 5);
    assert_eq!(&buf.unwrap()[..], b"hello");
}

#[tokio::test]
async fn recv_appends_to_buffer() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"world").unwrap();

    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(b"hello ");
    let [(received, buf)] = completions(ring.recv(b, buf).submit().await);

    assert_eq!(received.unwrap(), 5);
    assert_eq!(&buf.unwrap()[..], b"hello world");
}

#[tokio::test]
async fn recv_waits_for_data() {
    let Some(_) = ring().await else { return };
    let (a, b) = tcp_pair();

    let recv = tokio::spawn(async move {
        NetRing::new()
            .recv(b, Vec::with_capacity(16))
            .submit()
            .await
    });
    // Let the task submit its receive before any data is sent.
    tokio::task::yield_now().await;
    (&*a).write_all(b"late").unwrap();

    let done = timeout(PATIENCE, recv).await.unwrap().unwrap();
    let [(received, buf)] = completions(done);
    assert_eq!(received.unwrap(), 4);
    assert_eq!(&buf.unwrap()[..], b"late");
}

#[tokio::test]
async fn recv_at_end_of_stream() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    a.shutdown(Shutdown::Write).unwrap();

    let [(received, buf)] = completions(ring.recv(b, Vec::with_capacity(16)).submit().await);

    assert_eq!(received.unwrap(), 0);
    assert!(buf.unwrap().is_empty());
}

#[tokio::test]
async fn send_zc_gives_back_the_buffer() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    let data = pattern(4 << 20);
    let reader = thread::spawn(move || {
        let mut got = Vec::new();
        (&*b).read_to_end(&mut got).unwrap();
        got
    });

    let [(sent, buf)] = completions(ring.send_zc(a.clone(), data.clone()).submit().await);
    if no_zero_copy(&sent) {
        return;
    }

    // The whole buffer is sent at once, and is given back once the kernel is
    // done with it.
    assert_eq!(sent.unwrap(), data.len());
    assert_eq!(buf.unwrap().into_vec(), data);
    a.shutdown(Shutdown::Write).unwrap();
    assert!(reader.join().unwrap() == data);
}

#[tokio::test]
async fn send_zc_on_a_unix_socket_is_unsupported() {
    let Some(mut ring) = ring().await else { return };
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();

    let [(sent, buf)] = completions(ring.send_zc(Arc::new(a), b"x".to_vec()).submit().await);
    if no_zero_copy(&sent) {
        return;
    }

    assert_eq!(os_error(sent), libc::EOPNOTSUPP);
    assert_eq!(&buf.unwrap()[..], b"x");
}

#[tokio::test]
async fn send_sends_the_whole_buffer() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    // Larger than the socket buffers, so the kernel sends it in several steps.
    let data = pattern(8 << 20);
    let reader = thread::spawn(move || {
        let mut got = Vec::new();
        (&*b).read_to_end(&mut got).unwrap();
        got
    });

    let [(sent, _)] = completions(ring.send(a.clone(), data.clone()).submit().await);

    assert_eq!(sent.unwrap(), data.len());
    a.shutdown(Shutdown::Write).unwrap();
    assert!(reader.join().unwrap() == data);
}

#[tokio::test]
async fn recv_pooled_takes_a_buffer_from_the_pool() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(4, 64) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"ping").unwrap();

    let [(received, buf)] = completions(ring.recv_pooled(b, &pool).submit().await);

    assert_eq!(received.unwrap(), 4);
    let buf = buf.unwrap();
    assert!(matches!(buf, NetBuf::Pooled(_)));
    assert_eq!(&buf[..], b"ping");
}

#[tokio::test]
async fn recv_pooled_receives_at_most_a_buffer() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(2, 4) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"abcdef").unwrap();
    wait_for_data(&b);

    let [(first, x), (second, y)] = completions(
        ring.recv_pooled(b.clone(), &pool)
            .link()
            .recv_pooled(b, &pool)
            .submit()
            .await,
    );

    assert_eq!(first.unwrap(), 4);
    assert_eq!(&x.unwrap()[..], b"abcd");
    assert_eq!(second.unwrap(), 2);
    assert_eq!(&y.unwrap()[..], b"ef");
}

#[tokio::test]
async fn pooled_buffers_go_back_to_the_pool() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();

    // The pool has one buffer, so each receive needs the last one to have
    // given it back.
    for i in 0..10u8 {
        (&*a).write_all(&[i; 3]).unwrap();
        let [(received, buf)] = completions(ring.recv_pooled(b.clone(), &pool).submit().await);
        assert_eq!(received.unwrap(), 3);
        assert_eq!(&buf.unwrap()[..], [i; 3]);
    }
}

#[tokio::test]
async fn recv_pooled_fails_while_the_pool_is_empty() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();

    (&*a).write_all(b"a").unwrap();
    let [(received, held)] = completions(ring.recv_pooled(b.clone(), &pool).submit().await);
    assert_eq!(received.unwrap(), 1);

    (&*a).write_all(b"b").unwrap();
    let [(received, buf)] = completions(ring.recv_pooled(b.clone(), &pool).submit().await);
    assert_eq!(os_error(received), libc::ENOBUFS);
    assert!(buf.is_none());

    // The failed receive left the data, which the next one gets once the
    // buffer is back.
    drop(held);
    let [(received, buf)] = completions(ring.recv_pooled(b, &pool).submit().await);
    assert_eq!(received.unwrap(), 1);
    assert_eq!(&buf.unwrap()[..], b"b");
}

#[tokio::test]
async fn pooled_buffer_is_sent_back_as_is() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(2, 64) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"echo").unwrap();

    let [(received, buf)] = completions(ring.recv_pooled(b.clone(), &pool).submit().await);
    assert_eq!(received.unwrap(), 4);

    let [(sent, buf)] = completions(ring.send(b, buf.unwrap()).submit().await);
    assert_eq!(sent.unwrap(), 4);
    assert!(matches!(buf, Some(NetBuf::Pooled(_))));

    let mut echoed = [0; 4];
    (&*a).read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"echo");
}

#[tokio::test]
async fn pooled_buffer_is_sent_back_with_zero_copy() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(2, 64) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"echo").unwrap();

    let [(received, buf)] = completions(ring.recv_pooled(b.clone(), &pool).submit().await);
    assert_eq!(received.unwrap(), 4);

    let [(sent, buf)] = completions(ring.send_zc(b, buf.unwrap()).submit().await);
    if no_zero_copy(&sent) {
        return;
    }
    assert_eq!(sent.unwrap(), 4);
    assert_eq!(&buf.unwrap()[..], b"echo");

    let mut echoed = [0; 4];
    (&*a).read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"echo");
}

#[tokio::test]
async fn send_linked_to_the_recv_of_the_reply() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(4, 64) else { return };
    let (a, b) = tcp_pair();
    let peer = thread::spawn(move || {
        let mut request = [0; 4];
        (&*b).read_exact(&mut request).unwrap();
        assert_eq!(&request, b"ping");
        (&*b).write_all(b"pong").unwrap();
    });

    let done = ring
        .send(a.clone(), b"ping".to_vec())
        .link()
        .recv_pooled(a, &pool)
        .submit();
    let [(sent, _), (received, reply)] = completions(timeout(PATIENCE, done).await.unwrap());

    assert_eq!(sent.unwrap(), 4);
    assert_eq!(received.unwrap(), 4);
    assert_eq!(&reply.unwrap()[..], b"pong");
    peer.join().unwrap();
}

#[tokio::test]
async fn failed_send_cancels_the_link() {
    let Some(mut ring) = ring().await else { return };
    let (a, _b) = tcp_pair();
    a.shutdown(Shutdown::Write).unwrap();

    let [(sent, buf), (received, _)] = completions(
        ring.send(a.clone(), b"x".to_vec())
            .link()
            .recv(a, Vec::with_capacity(16))
            .submit()
            .await,
    );

    // The send fails with `EPIPE` instead of raising `SIGPIPE`.
    assert_eq!(os_error(sent), libc::EPIPE);
    assert_eq!(&buf.unwrap()[..], b"x");
    assert_eq!(os_error(received), libc::ECANCELED);
}

#[tokio::test]
async fn short_recv_doesnt_break_a_link() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"abc").unwrap();
    wait_for_data(&b);

    let [(received, buf), (next, _)] = completions(
        ring.recv(b, Vec::with_capacity(16))
            .link()
            .nop()
            .submit()
            .await,
    );

    assert_eq!(received.unwrap(), 3);
    assert_eq!(&buf.unwrap()[..], b"abc");
    next.unwrap();
}

#[tokio::test]
async fn end_of_stream_doesnt_break_a_link() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    a.shutdown(Shutdown::Write).unwrap();

    let [(received, _), (next, _)] = completions(
        ring.recv(b, Vec::with_capacity(16))
            .link()
            .nop()
            .submit()
            .await,
    );

    assert_eq!(received.unwrap(), 0);
    next.unwrap();
}

#[tokio::test]
async fn linked_sends_keep_their_order() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();
    let reader = thread::spawn(move || {
        let mut got = Vec::new();
        (&*b).read_to_end(&mut got).unwrap();
        got
    });

    let chunks: Vec<Vec<u8>> = (0..8u8).map(|i| vec![i; 256 << 10]).collect();
    let done = ring
        .batch(chunks.clone(), |ring, chunk| {
            ring.send(a.clone(), chunk).link()
        })
        .submit()
        .await;

    for ((sent, _), chunk) in done.into_iter().zip(&chunks) {
        assert_eq!(sent.unwrap(), chunk.len());
    }
    a.shutdown(Shutdown::Write).unwrap();
    assert!(reader.join().unwrap() == chunks.concat());
}

#[tokio::test]
async fn linked_pooled_recvs_take_one_datagram_each() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(4, 64) else { return };
    let (a, b) = udp_pair();

    let datagrams = [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()];
    let sent = ring
        .batch(datagrams.clone(), |ring, datagram| {
            ring.send(a.clone(), datagram).link()
        })
        .submit()
        .await;
    assert!(sent.into_iter().all(|(sent, _)| sent.is_ok()));

    let received = ring
        .batch(0..3, |ring, _| ring.recv_pooled(b.clone(), &pool).link())
        .submit()
        .await;

    for ((n, buf), datagram) in received.into_iter().zip(&datagrams) {
        assert_eq!(n.unwrap(), datagram.len());
        assert_eq!(&buf.unwrap()[..], &datagram[..]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pooled_recvs_from_many_threads() {
    let Some(_) = ring().await else { return };
    let Some(pool) = pool(8, 64) else { return };
    let pool = Arc::new(pool);

    // More tasks than buffers, on several threads, so buffers go back to the
    // pool from several threads at once, and receives find it empty at times.
    let mut tasks = tokio::task::JoinSet::new();
    for task in 0..32u8 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let (a, b) = tcp_pair();
            for round in 0..50u8 {
                let message = [task, round];
                (&*a).write_all(&message).unwrap();
                loop {
                    let done = NetRing::new().recv_pooled(b.clone(), &pool).submit().await;
                    let [(received, buf)] = completions(done);
                    match received {
                        Ok(n) => {
                            assert_eq!(n, 2);
                            assert_eq!(&buf.unwrap()[..], message);
                            break;
                        }
                        Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {
                            tokio::task::yield_now().await;
                        }
                        Err(e) => panic!("unexpected error: {e}"),
                    }
                }
            }
        });
    }

    timeout(PATIENCE, tasks.join_all()).await.unwrap();
}

#[tokio::test]
async fn dropping_a_pending_recv_cancels_it() {
    let Some(mut ring) = ring().await else { return };
    let (a, b) = tcp_pair();

    let mut submit = task::spawn(ring.recv(b.clone(), Vec::with_capacity(16)).submit());
    assert!(submit.poll().is_pending());
    drop(submit);

    // The dropped receive was cancelled, so it leaves the data to this one.
    (&*a).write_all(b"data").unwrap();
    let done = timeout(PATIENCE, ring.recv(b, Vec::with_capacity(16)).submit()).await;
    let [(received, buf)] = completions(done.expect("the dropped receive took the data"));
    assert_eq!(received.unwrap(), 4);
    assert_eq!(&buf.unwrap()[..], b"data");
}

#[tokio::test]
async fn dropping_a_pending_pooled_recv_leaves_the_pool_whole() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();

    let mut submit = task::spawn(ring.recv_pooled(b.clone(), &pool).submit());
    assert!(submit.poll().is_pending());
    drop(submit);

    (&*a).write_all(b"data").unwrap();
    let done = timeout(PATIENCE, ring.recv_pooled(b, &pool).submit()).await;
    let [(received, buf)] = completions(done.expect("the dropped receive took the data"));
    assert_eq!(received.unwrap(), 4);
    assert_eq!(&buf.unwrap()[..], b"data");
}

#[tokio::test]
async fn dropping_a_completed_pooled_recv_gives_its_buffer_back() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"lost").unwrap();
    wait_for_data(&b);

    // The receive completes as it is submitted, but the driver only sees it
    // once it next checks for completions, after the future is dropped.
    let mut submit = task::spawn(ring.recv_pooled(b.clone(), &pool).submit());
    assert!(submit.poll().is_pending());
    drop(submit);
    let [(res, _)] = completions(ring.nop().submit().await);
    res.unwrap();

    // The dropped receive gave its buffer back to the pool.
    (&*a).write_all(b"kept").unwrap();
    let [(received, buf)] = completions(ring.recv_pooled(b, &pool).submit().await);
    assert_eq!(received.unwrap(), 4);
    assert_eq!(&buf.unwrap()[..], b"kept");
}

#[tokio::test]
async fn dropping_a_pending_send_zc_keeps_its_buffer() {
    let Some(mut ring) = ring().await else { return };
    let (a, _b) = tcp_pair();

    // The peer doesn't read, so the send waits for room in the socket buffers.
    let mut submit = task::spawn(ring.send_zc(a, pattern(32 << 20)).submit());
    assert!(submit.poll().is_pending());
    drop(submit);

    // The driver keeps the buffer until the kernel is done with it, and the
    // ring keeps working.
    let [(res, _)] = completions(ring.nop().submit().await);
    res.unwrap();
}

#[tokio::test]
async fn dropping_the_pool_fails_the_recvs_that_didnt_pick_a_buffer() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"data").unwrap();

    ring.recv_pooled(b, &pool);
    drop(pool);
    let [(received, buf)] = completions(ring.submit().await);

    assert_eq!(os_error(received), libc::ENOBUFS);
    assert!(buf.is_none());
}

#[tokio::test]
async fn pooled_buffers_outlive_their_pool() {
    let Some(mut ring) = ring().await else { return };
    let Some(pool) = pool(1, 16) else { return };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"data").unwrap();

    let [(received, buf)] = completions(ring.recv_pooled(b, &pool).submit().await);
    assert_eq!(received.unwrap(), 4);
    drop(pool);

    assert_eq!(&buf.unwrap()[..], b"data");
}

#[test]
fn dropping_the_runtime_with_a_pending_recv() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    if rt.block_on(ring()).is_none() {
        return;
    }
    // The peer stays open and sends nothing, so the receive never completes
    // on its own.
    let (_a, b) = tcp_pair();

    rt.spawn(async move {
        NetRing::new()
            .recv(b, Vec::with_capacity(16))
            .submit()
            .await
    });
    // Let the task submit its receive.
    rt.block_on(tokio::task::yield_now());

    // Shutting down waits for the operations in flight, so it only returns
    // if the receive was cancelled.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        drop(rt);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(PATIENCE)
        .expect("the runtime waits for the pending receive");
}

#[test]
fn pooled_recv_on_another_runtime_finds_no_pool() {
    let new_rt = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let (rt, other) = (new_rt(), new_rt());
    if rt.block_on(ring()).is_none() {
        return;
    }
    let Some(pool) = rt.block_on(async { pool(1, 16) }) else {
        return;
    };
    let (a, b) = tcp_pair();
    (&*a).write_all(b"data").unwrap();

    let done = other.block_on(NetRing::new().recv_pooled(b, &pool).submit());

    let [(received, buf)] = completions(done);
    assert_eq!(os_error(received), libc::ENOBUFS);
    assert!(buf.is_none());
}

#[test]
fn pool_needs_a_runtime_with_io_uring() {
    BufPool::new(1, 16).unwrap_err();

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let err = BufPool::new(1, 16).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

#[tokio::test]
async fn pool_size_is_checked() {
    let Some(_) = ring().await else { return };

    for (count, size) in [(0, 16), (1, 0), (u16::MAX, 16)] {
        let err = BufPool::new(count, size).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
