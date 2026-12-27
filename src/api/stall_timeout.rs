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

//! Closes connections whose client stops reading (issue #563).

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

/// A connection on which a write fails once it has waited for `timeout`
/// without the client taking any data. The wait starts when the send buffer of
/// the kernel is full and ends with every byte that fits again, so a slow
/// client that keeps reading is not affected.
pub(super) struct StallTimeout<IO> {
    io: IO,
    timeout: Duration,
    /// Allocated at the first wait, because most connections never have one.
    deadline: Option<Pin<Box<Sleep>>>,
    waiting: bool,
}

impl<IO> StallTimeout<IO> {
    pub(super) fn new(io: IO, timeout: Duration) -> Self {
        Self {
            io,
            timeout,
            deadline: None,
            waiting: false,
        }
    }

    /// Pass on the result of a write, or fail when it has waited too long.
    fn check<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.waiting = false;
            return result;
        }
        let timeout = self.timeout;
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if !self.waiting {
            self.waiting = true;
            deadline.as_mut().reset(Instant::now() + timeout);
        }
        // Also makes the timer wake the task.
        deadline.as_mut().poll(cx).map(|()| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client stopped reading",
            ))
        })
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for StallTimeout<IO> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for StallTimeout<IO> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, buf);
        self.check(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.check(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    // Neither of these waits for the client on a TCP or Unix socket.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// The pipe holds 8 bytes, so every write waits for the reader.
    #[tokio::test(start_paused = true)]
    async fn only_a_client_that_takes_nothing_times_out() {
        let (io, mut client) = tokio::io::duplex(8);
        let mut io = StallTimeout::new(io, TIMEOUT);
        let reader = tokio::spawn(async move {
            // Slow, but never idle for the whole timeout.
            let mut buffer = [0u8; 8];
            for _ in 0..10 {
                tokio::time::sleep(TIMEOUT * 2 / 3).await;
                client.read_exact(&mut buffer).await.unwrap();
            }
            client
        });
        io.write_all(&[0; 80]).await.unwrap();
        let _client = reader.await.unwrap();

        // Time without a pending write does not count.
        tokio::time::sleep(TIMEOUT * 3).await;
        io.write_all(&[0; 8]).await.unwrap();
        let started = Instant::now();
        let error = io.write_all(&[0; 8]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed().as_secs(), TIMEOUT.as_secs());
    }
}
