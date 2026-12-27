// Copyright 2025 Lablup Inc. and Jeongkyu Shin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A TCP stream that ends when its owner is gone.
//!
//! russh runs each connection in a detached task. Dropping the
//! [`Handle`](russh::client::Handle), or the future that connects, does not
//! stop that task while a key exchange is active, and every packet from the
//! peer re-arms the inactivity timer. A peer could therefore keep the task
//! and its socket for as long as it sends packets. This wrapper makes the
//! stream fail as soon as the owner is dropped, which ends the task.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

pub(crate) struct OwnedStream {
    socket: TcpStream,
    owner: oneshot::Receiver<Infallible>,
    /// `owner` has completed and must not be polled again.
    gone: bool,
}

impl OwnedStream {
    /// The stream works until the returned sender is dropped.
    pub(crate) fn new(socket: TcpStream) -> (oneshot::Sender<Infallible>, Self) {
        let (sender, owner) = oneshot::channel();
        let stream = Self {
            socket,
            owner,
            gone: false,
        };
        (sender, stream)
    }

    /// Fails once the owner is gone, and otherwise registers the task to be
    /// woken when that happens.
    fn check_owner(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        self.gone = self.gone || Pin::new(&mut self.owner).poll(cx).is_ready();
        if self.gone {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the SSH session was dropped",
            ));
        }
        Ok(())
    }
}

impl AsyncRead for OwnedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_owner(cx)?;
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for OwnedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_owner(cx)?;
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
