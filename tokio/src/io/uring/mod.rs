//! Operations submitted directly to the runtime's io_uring instance.
//!
//! [`Ring`] collects operations on files, and [`NetRing`] operations on
//! sockets, and each submits them at once. They run independently, unless they
//! are linked to run in order. A receive can take its buffer from a
//! [`BufPool`] only once data arrives, so it doesn't need to know how many
//! bytes will come.
//!
//! This module is only available on Linux, when Tokio is built with
//! `--cfg tokio_unstable` and the `io-uring` feature, and only works on runtimes
//! with io_uring enabled.

pub(crate) mod batch;
pub(crate) mod buf_pool;
pub(crate) mod net;
pub(crate) mod open;
pub(crate) mod read;
pub(crate) mod rename;
pub(crate) mod ring;
pub(crate) mod statx;
pub(crate) mod utils;
pub(crate) mod write;

pub use buf_pool::{BufPool, PoolBuf};
pub use net::{NetBuf, NetRing, NetSubmit};
pub use ring::{Ring, Submit};
