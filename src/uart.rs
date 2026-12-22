//! UART ports that can be bridged to an SSH session (or the local console).

use core::cell::RefCell;

use embassy_futures::select::{Either, select};
use embassy_stm32::pac;
use embassy_stm32::usart::{self, BufferedUart, DataBits, Parity, StopBits};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{Duration, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use heapless::{Deque, String};

pub use term_core::serial::{ESCAPE_NAME, LineConfig};
use term_core::serial::split_escape;

/// Who is using a port (`user@tty`), shown by `uart`.
pub type Owner = String<24>;

/// USART peripheral configuration for a line setting.
pub fn usart_config(line: LineConfig) -> usart::Config {
    let mut c = usart::Config::default();
    c.baudrate = line.baud;
    c.data_bits = if line.data_bits == 7 { DataBits::DataBits7 } else { DataBits::DataBits8 };
    c.parity = match line.parity {
        b'E' => Parity::ParityEven,
        b'O' => Parity::ParityOdd,
        _ => Parity::ParityNone,
    };
    c.stop_bits = if line.stop_bits == 2 { StopBits::STOP2 } else { StopBits::STOP1 };
    c
}

pub struct Port {
    pub name: &'static str,
    pub pins: &'static str,
    uart: Mutex<CriticalSectionRawMutex, BufferedUart<'static>>,
    /// The USART's registers, to restart TX interrupts after reconfiguring.
    regs: pac::usart::Usart,
    /// Size of the driver's TX buffer.
    tx_buf: usize,
    config: CriticalSectionMutex<RefCell<LineConfig>>,
    owner: CriticalSectionMutex<RefCell<Option<Owner>>>,
}

pub enum OpenError {
    Busy(Owner),
    BadConfig,
}

/// Exclusive use of a port for the duration of a bridge.
pub struct PortGuard<'a> {
    port: &'a Port,
    uart: MutexGuard<'a, CriticalSectionRawMutex, BufferedUart<'static>>,
}

impl Drop for PortGuard<'_> {
    fn drop(&mut self) {
        self.port.owner.lock(|o| *o.borrow_mut() = None);
    }
}

/// Longest wait for queued output to leave before the line settings change.
const DRAIN_BEFORE_RECONFIG: Duration = Duration::from_secs(2);

impl Port {
    pub fn new(
        name: &'static str,
        pins: &'static str,
        uart: BufferedUart<'static>,
        regs: pac::usart::Usart,
        tx_buf: usize,
        config: LineConfig,
    ) -> Self {
        Self {
            name,
            pins,
            uart: Mutex::new(uart),
            regs,
            tx_buf,
            config: CriticalSectionMutex::new(RefCell::new(config)),
            owner: CriticalSectionMutex::new(RefCell::new(None)),
        }
    }

    pub fn config(&self) -> LineConfig {
        self.config.lock(|c| *c.borrow())
    }

    pub fn owner(&self) -> Option<Owner> {
        self.owner.lock(|o| o.borrow().clone())
    }

    /// Take the port (without waiting for another user) and apply `config`
    /// if it differs.
    pub async fn open(&self, who: &str, config: LineConfig) -> Result<PortGuard<'_>, OpenError> {
        let Ok(mut uart) = self.uart.try_lock() else {
            return Err(OpenError::Busy(self.owner().unwrap_or_default()));
        };
        if config != self.config() {
            // Let the previous session's output leave at its own speed.
            let _ = with_timeout(DRAIN_BEFORE_RECONFIG, uart.flush()).await;
            let r = uart.set_config(&usart_config(config));
            if r.is_err() {
                // embassy leaves the USART disabled (and its interrupt off)
                // when reconfiguring fails; put the old settings back so the
                // port keeps working.
                let _ = uart.set_config(&usart_config(self.config()));
            }
            // embassy-stm32 0.6: reconfiguring clears the TX interrupt
            // enables and only RX ones are turned back on. Anything still
            // queued would never be sent and `flush` would never finish
            // (TC never fires). Restart them: the handler sends what is
            // left, then reports completion and turns them off again.
            cortex_m::interrupt::free(|_| {
                self.regs.cr1().modify(|w| {
                    w.set_txeie(true);
                    w.set_tcie(true);
                })
            });
            r.map_err(|_| OpenError::BadConfig)?;
            self.config.lock(|c| *c.borrow_mut() = config);
        }
        let owner = Owner::try_from(who).unwrap_or_default();
        self.owner.lock(|o| *o.borrow_mut() = Some(owner));
        Ok(PortGuard { port: self, uart })
    }
}

/// Largest write handed to the UART driver at once (and never more than
/// half its TX buffer, see `Paced::new`).
const TX_CHUNK: usize = 512;
/// Longest wait on the driver before polling it again.
const TX_POLL: Duration = Duration::from_millis(50);

/// UART writer with a workaround for embassy-stm32 0.6: `write` returns
/// Pending without registering a waker when the TX buffer lacks room, so
/// output can stall until some other interrupt (a received byte) polls
/// the task again. `flush` does register the waker: wait for the buffer to
/// drain first, after which a chunk always fits. Every wait is bounded and
/// retried, so a lost wake-up only costs `TX_POLL`.
pub struct Paced<U> {
    io: U,
    chunk: usize,
}

impl<U> Paced<U> {
    /// `tx_buf`: size of the driver's TX buffer.
    pub fn new(io: U, tx_buf: usize) -> Self {
        Self { io, chunk: TX_CHUNK.min(tx_buf / 2).max(1) }
    }
}

impl<U: ErrorType> ErrorType for Paced<U> {
    type Error = U::Error;
}

impl<U: Read> Read for Paced<U> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, U::Error> {
        self.io.read(buf).await
    }
}

impl<U: Write> Write for Paced<U> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, U::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = &buf[..buf.len().min(self.chunk)];
        loop {
            if let Ok(r) = with_timeout(TX_POLL, self.io.flush()).await {
                r?;
            }
            if let Ok(r) = with_timeout(TX_POLL, self.io.write(chunk)).await {
                return r;
            }
        }
    }

    async fn flush(&mut self) -> Result<(), U::Error> {
        self.io.flush().await
    }
}

/// Byte counts of one bridge session. (Line errors are not available:
/// the embassy buffered driver only logs framing / parity / overrun
/// errors in its interrupt handler.)
#[derive(Default)]
pub struct Stats {
    // u64: a long bridge at a high baud rate passes 4 GiB (overflow checks
    // are on in release builds too).
    pub to_uart: u64,
    pub from_uart: u64,
}

pub enum End {
    /// User pressed the escape key; this many bytes read after it were not
    /// used (the caller can give them back to the terminal).
    Escape { unused: usize },
    /// The terminal side closed (EOF).
    Eof,
}

/// Keys typed into a bridge, waiting for the (possibly slow) UART.
const TO_UART_QUEUE: usize = 512;
/// Longest wait at the end of a bridge for queued output to be sent.
const DRAIN_AT_END: Duration = Duration::from_millis(500);

/// What the UART side of a bridge did.
enum UartIo {
    Read(Result<usize, usart::Error>),
    Written(Result<usize, usart::Error>),
}

/// Copy bytes both ways between `term` and the UART until the escape key
/// or EOF on the terminal side. Errors on `term` are returned.
///
/// Keys go through a queue, so a slow UART (300 baud) delays neither the
/// device's output nor the escape key.
pub async fn bridge<T: Read + Write>(
    term: &mut T,
    port: &mut PortGuard<'_>,
    stats: &mut Stats,
) -> Result<End, T::Error> {
    // With 7 data bits + parity the USART puts the parity bit in bit 7 of
    // the received byte: strip it.
    let mask = if port.port.config().data_bits == 7 { 0x7F } else { 0xFF };
    let tx_buf = port.port.tx_buf;
    let (tx, mut rx) = port.uart.split_ref();
    let mut tx = Paced::new(tx, tx_buf);
    let mut from_term = [0u8; 256];
    let mut from_uart = [0u8; 256];
    let mut queue = Deque::<u8, TO_UART_QUEUE>::new();
    // `select` polls in order and takes the first that is ready. A device
    // sending faster than `term` can show always has data ready, so after
    // each read the UART output goes first: otherwise a Ctrl-C meant to
    // stop the flood would never be sent.
    let mut write_first = false;

    // Drop whatever arrived while nobody was listening (bounded, in case the
    // device is continuously transmitting).
    for _ in 0..32 {
        match with_timeout(Duration::from_millis(2), rx.read(&mut from_uart)).await {
            Ok(Ok(n)) if n > 0 => continue,
            _ => break,
        }
    }

    let end = loop {
        let room = TO_UART_QUEUE - queue.len();
        let (front, _) = queue.as_slices();
        // All three are cancel-safe: nothing is lost when another one wins.
        let term_read = async {
            if room == 0 {
                core::future::pending().await
            } else {
                term.read(&mut from_term[..room.min(256)]).await
            }
        };
        let uart_write = async {
            if front.is_empty() {
                core::future::pending().await
            } else {
                tx.write(front).await
            }
        };
        let uart_io = async {
            if write_first {
                match select(uart_write, rx.read(&mut from_uart)).await {
                    Either::First(r) => UartIo::Written(r),
                    Either::Second(r) => UartIo::Read(r),
                }
            } else {
                match select(rx.read(&mut from_uart), uart_write).await {
                    Either::First(r) => UartIo::Read(r),
                    Either::Second(r) => UartIo::Written(r),
                }
            }
        };
        match select(term_read, uart_io).await {
            Either::First(r) => {
                let n = r?;
                if n == 0 {
                    break End::Eof;
                }
                let (data, escaped) = split_escape(&from_term[..n]);
                for &b in data {
                    let _ = queue.push_back(b); // room was checked
                }
                if escaped {
                    break End::Escape { unused: n - data.len() - 1 };
                }
            }
            Either::Second(UartIo::Read(r)) => {
                write_first = true;
                if let Ok(n) = r {
                    for b in &mut from_uart[..n] {
                        *b &= mask;
                    }
                    term.write_all(&from_uart[..n]).await?;
                    stats.from_uart += n as u64;
                }
            }
            Either::Second(UartIo::Written(r)) => {
                write_first = false;
                if let Ok(n) = r {
                    for _ in 0..n {
                        queue.pop_front();
                    }
                    stats.to_uart += n as u64;
                }
            }
        }
    };

    // Send what is still queued (briefly: the user asked to leave) and let
    // it leave the UART before the port can be reconfigured.
    let _ = with_timeout(DRAIN_AT_END, async {
        while !queue.is_empty() {
            let (front, _) = queue.as_slices();
            match tx.write(front).await {
                Ok(n) => {
                    for _ in 0..n {
                        queue.pop_front();
                    }
                    stats.to_uart += n as u64;
                }
                Err(_) => break,
            }
        }
        let _ = tx.flush().await;
    })
    .await;
    Ok(end)
}
