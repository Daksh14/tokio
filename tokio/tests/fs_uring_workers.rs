//! Multi-thread runtimes have one io_uring per worker.

#![cfg(all(
    tokio_unstable,
    feature = "io-uring",
    feature = "rt-multi-thread",
    feature = "fs",
    target_os = "linux"
))]

use std::future::{poll_fn, Future};
use std::io::Write;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::fs::{metadata, read, File};
use tokio::io::AsyncReadExt;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::{block_in_place, JoinHandle};

fn rt(workers: usize) -> Runtime {
    let mut builder = Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .enable_all()
        .build()
        .unwrap()
}

fn join<T>(rt: &Runtime, task: JoinHandle<T>) -> T {
    let task = async { tokio::time::timeout(Duration::from_secs(10), task).await };
    rt.block_on(task).expect("missed a completion").unwrap()
}

fn temp_file() -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(b"hello").unwrap();
    file
}

#[test]
fn concurrent_reads() {
    let file = temp_file();
    let rt = rt(4);
    let tasks = [(); 200].map(|()| {
        let path = file.path().to_owned();
        rt.spawn(async move {
            for _ in 0..50 {
                assert_eq!(read(&path).await.unwrap(), b"hello");
            }
        })
    });
    for task in tasks {
        join(&rt, task);
    }
}

// Operations that complete when all workers may sleep already.
#[test]
fn late_completions() {
    let file = temp_file();
    let rt = rt(2);
    for i in 0..500 {
        // Completes in a thread of the kernel.
        let path = file.path().to_owned();
        let len = join(&rt, rt.spawn(async { metadata(path).await.unwrap().len() }));
        assert_eq!(len, 5);

        // Completes once there is data.
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut reader = File::from_std(OwnedFd::from(reader).into());
        let task = rt.spawn(async move { reader.read_u8().await.unwrap() });
        std::thread::sleep(Duration::from_micros(i % 100 * 5));
        writer.write_all(&[i as u8]).unwrap();
        assert_eq!(join(&rt, task), i as u8);
    }
}

// The thread gives its worker away while the worker has queued operations.
#[test]
fn block_in_place_with_queued_operations() {
    let file = temp_file();
    let rt = rt(2);
    let tasks = [(); 20].map(|()| {
        let path = file.path().to_owned();
        rt.spawn(async move {
            let queued = tokio::spawn(read(path.clone()));
            tokio::task::yield_now().await;
            let nested = block_in_place(|| Handle::current().block_on(read(path)));
            assert_eq!(nested.unwrap(), queued.await.unwrap().unwrap());
        })
    });
    for task in tasks {
        join(&rt, task);
    }
}

// A worker must not queue operations of another runtime on its own ring.
#[test]
fn operation_of_another_runtime() {
    let file = temp_file();
    let (a, b) = (rt(2), rt(1));
    let (path, other) = (file.path().to_owned(), b.handle().clone());
    let mut read = Box::pin(read(path));
    let task = a.spawn(poll_fn(move |cx| {
        let _enter = other.enter();
        read.as_mut().poll(cx)
    }));
    assert_eq!(join(&a, task).unwrap(), b"hello");
}

#[test]
fn abort_and_shutdown() {
    let file = temp_file();
    for round in 0..20 {
        let rt = rt(3);
        let tasks = [(); 50].map(|()| {
            let path = file.path().to_owned();
            rt.spawn(async move { while read(&path).await.is_ok() {} })
        });
        std::thread::sleep(Duration::from_micros(round * 100));
        tasks.iter().step_by(2).for_each(JoinHandle::abort);
    }
}
