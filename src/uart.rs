//! UART ports that can be bridged to an SSH session (or the local console).

use core::cell::RefCell;

use embassy_futures::select::{Either, select};
use embassy_stm32::usart::{self, BufferedUart, DataBits, Parity, StopBits};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{Duration, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use heapless::String;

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

impl Port {
    pub fn new(name: &'static str, pins: &'static str, uart: BufferedUart<'static>, config: LineConfig) -> Self {
        Self {
            name,
            pins,
            uart: Mutex::new(uart),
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

    /// Take the port (non-blocking) and apply `config` if it differs.
    pub fn open(&self, who: &str, config: LineConfig) -> Result<PortGuard<'_>, OpenError> {
        let Ok(mut uart) = self.uart.try_lock() else {
            return Err(OpenError::Busy(self.owner().unwrap_or_default()));
        };
        if config != self.config() {
            uart.set_config(&usart_config(config)).map_err(|_| OpenError::BadConfig)?;
            self.config.lock(|c| *c.borrow_mut() = config);
        }
        let owner = Owner::try_from(who).unwrap_or_default();
        self.owner.lock(|o| *o.borrow_mut() = Some(owner));
        Ok(PortGuard { port: self, uart })
    }
}

/// Largest write handed to a `BufferedUart` at once. Every UART that is
/// written through `Paced` must have a TX buffer at least this large.
const TX_CHUNK: usize = 512;

/// `BufferedUart` with a workaround for embassy-stm32 0.6: its `write`
/// returns Pending without registering a waker when the TX buffer lacks
/// room, so output stalls until some other interrupt (a received byte)
/// polls the task again. `flush` does register the waker, so wait for the
/// buffer to drain first; a chunk of `TX_CHUNK` then always fits.
pub struct Paced<'a, 'd>(pub &'a mut BufferedUart<'d>);

impl ErrorType for Paced<'_, '_> {
    type Error = usart::Error;
}

impl Read for Paced<'_, '_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, usart::Error> {
        self.0.read(buf).await
    }
}

impl Write for Paced<'_, '_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, usart::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.flush().await?;
        self.0.write(&buf[..buf.len().min(TX_CHUNK)]).await
    }

    async fn flush(&mut self) -> Result<(), usart::Error> {
        self.0.flush().await
    }
}

/// Byte counts of one bridge session. (Line errors are not available:
/// the embassy buffered driver only logs framing / parity / overrun
/// errors in its interrupt handler.)
#[derive(Default)]
pub struct Stats {
    pub to_uart: u32,
    pub from_uart: u32,
}

pub enum End {
    /// User pressed the escape key; this many bytes read after it were not
    /// used (the caller can give them back to the terminal).
    Escape { unused: usize },
    /// The terminal side closed (EOF).
    Eof,
}

/// Copy bytes both ways between `term` and the UART until the escape key
/// or EOF on the terminal side. Errors on `term` are returned.
pub async fn bridge<T: Read + Write>(
    term: &mut T,
    port: &mut PortGuard<'_>,
    stats: &mut Stats,
) -> Result<End, T::Error> {
    // With 7 data bits + parity the USART puts the parity bit in bit 7 of
    // the received byte: strip it.
    let mask = if port.port.config().data_bits == 7 { 0x7F } else { 0xFF };
    let mut uart = Paced(&mut port.uart);
    let mut from_term = [0u8; 256];
    let mut from_uart = [0u8; 256];

    // Drop whatever arrived while nobody was listening (bounded, in case the
    // device is continuously transmitting).
    for _ in 0..32 {
        match with_timeout(Duration::from_millis(2), uart.read(&mut from_uart)).await {
            Ok(Ok(n)) if n > 0 => continue,
            _ => break,
        }
    }

    loop {
        // Both reads are cancel-safe (data stays buffered if the other side wins).
        match select(term.read(&mut from_term), uart.read(&mut from_uart)).await {
            Either::First(r) => {
                let n = r?;
                if n == 0 {
                    return Ok(End::Eof);
                }
                let (data, escaped) = split_escape(&from_term[..n]);
                if !data.is_empty() && uart.write_all(data).await.is_ok() {
                    stats.to_uart += data.len() as u32;
                }
                if escaped {
                    let _ = uart.flush().await;
                    return Ok(End::Escape { unused: n - data.len() - 1 });
                }
            }
            Either::Second(r) => {
                if let Ok(n) = r {
                    for b in &mut from_uart[..n] {
                        *b &= mask;
                    }
                    term.write_all(&from_uart[..n]).await?;
                    stats.from_uart += n as u32;
                }
            }
        }
    }
}
