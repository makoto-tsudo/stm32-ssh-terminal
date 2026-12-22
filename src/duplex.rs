//! SSH channel that keeps taking input while its output waits.
//!
//! sunset handles no further packet until received channel data has been
//! read. If a write waits for the peer to open its window, and a key
//! arrived before that window adjustment, a program that only writes would
//! wait forever: the adjustment is behind the unread key.

use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{ErrorType, Read, Write};
use heapless::Deque;
use sunset_async::ChanInOut;

/// Input kept while output waits (a little more than sunset's receive
/// window of 1000 bytes).
const INPUT_BUF: usize = 1024;
/// With the input buffer full, how long a write may wait before input is
/// dropped to get at the packets behind it. Ordinary network delays are
/// shorter, so a large paste is not cut.
const STUCK_AFTER: Duration = Duration::from_secs(5);

pub struct Duplex<'g> {
    /// Two handles of one channel, to read and write at the same time.
    rx: ChanInOut<'g>,
    tx: ChanInOut<'g>,
    input: Deque<u8, INPUT_BUF>,
    /// Reading ended (EOF or error) during a write.
    rx_done: bool,
}

impl<'g> Duplex<'g> {
    pub fn new(io: ChanInOut<'g>) -> Self {
        Self { rx: io.clone(), tx: io, input: Deque::new(), rx_done: false }
    }
}

impl ErrorType for Duplex<'_> {
    type Error = sunset::Error;
}

impl Read for Duplex<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, sunset::Error> {
        if self.input.is_empty() || buf.is_empty() {
            // (Reports EOF or the error again after `rx_done`.)
            return self.rx.read(buf).await;
        }
        let mut n = 0;
        while n < buf.len()
            && let Some(b) = self.input.pop_front()
        {
            buf[n] = b;
            n += 1;
        }
        Ok(n)
    }
}

impl Write for Duplex<'_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, sunset::Error> {
        let stuck_at = Instant::now() + STUCK_AFTER;
        let mut chunk = [0u8; 64];
        loop {
            let room = INPUT_BUF - self.input.len();
            let (rx, rx_done) = (&mut self.rx, self.rx_done);
            let read = async {
                if rx_done {
                    core::future::pending::<()>().await;
                }
                if room == 0 {
                    Timer::at(stuck_at).await;
                    return rx.read(&mut chunk).await;
                }
                rx.read(&mut chunk[..room.min(64)]).await
            };
            // The write is polled first: input is only taken if it waits.
            match select(self.tx.write(buf), read).await {
                Either::First(r) => return r,
                Either::Second(Ok(n)) if n > 0 => {
                    for &b in &chunk[..n] {
                        // Fails only when full, i.e. stuck: dropped.
                        let _ = self.input.push_back(b);
                    }
                }
                Either::Second(_) => self.rx_done = true,
            }
        }
    }

    async fn flush(&mut self) -> Result<(), sunset::Error> {
        self.tx.flush().await
    }
}
