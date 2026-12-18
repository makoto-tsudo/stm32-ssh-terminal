//! UART ports that can be bridged to an SSH session (or the local console).

use core::cell::RefCell;
use core::fmt;

use embassy_futures::select::{Either, select};
use embassy_stm32::usart::{self, BufferedUart, DataBits, Parity, StopBits};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{Duration, with_timeout};
use embedded_io_async::{Read, Write};
use heapless::String;

/// Key that leaves the bridge and returns to the shell: Ctrl-]
/// (`~.` cannot be used: the OpenSSH client intercepts it).
pub const ESCAPE: u8 = 0x1d;
pub const ESCAPE_NAME: &str = "Ctrl-]";

pub type Owner = String<24>;

/// Line settings, e.g. 115200 8N1.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LineConfig {
    pub baud: u32,
    pub data_bits: u8, // 7 or 8
    pub parity: u8,    // b'N', b'E', b'O'
    pub stop_bits: u8, // 1 or 2
}

impl LineConfig {
    pub const DEFAULT: Self = Self { baud: 115_200, data_bits: 8, parity: b'N', stop_bits: 1 };

    /// Parse a frame format such as `8N1`, `7E1`, `8N2` into `self`.
    pub fn with_format(mut self, s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 3 {
            return None;
        }
        self.data_bits = match b[0] {
            b'7' => 7,
            b'8' => 8,
            _ => return None,
        };
        self.parity = match b[1].to_ascii_uppercase() {
            p @ (b'N' | b'E' | b'O') => p,
            _ => return None,
        };
        self.stop_bits = match b[2] {
            b'1' => 1,
            b'2' => 2,
            _ => return None,
        };
        // 7 data bits without parity is not supported by the USART word lengths.
        if self.data_bits == 7 && self.parity == b'N' {
            return None;
        }
        Some(self)
    }

    pub fn to_usart(self) -> usart::Config {
        let mut c = usart::Config::default();
        c.baudrate = self.baud;
        c.data_bits = if self.data_bits == 7 { DataBits::DataBits7 } else { DataBits::DataBits8 };
        c.parity = match self.parity {
            b'E' => Parity::ParityEven,
            b'O' => Parity::ParityOdd,
            _ => Parity::ParityNone,
        };
        c.stop_bits = if self.stop_bits == 2 { StopBits::STOP2 } else { StopBits::STOP1 };
        c
    }
}

impl fmt::Display for LineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}{}{}", self.baud, self.data_bits, self.parity as char, self.stop_bits)
    }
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
            uart.set_config(&config.to_usart()).map_err(|_| OpenError::BadConfig)?;
            self.config.lock(|c| *c.borrow_mut() = config);
        }
        let owner = Owner::try_from(who).unwrap_or_default();
        self.owner.lock(|o| *o.borrow_mut() = Some(owner));
        Ok(PortGuard { port: self, uart })
    }
}

#[derive(Default)]
pub struct Stats {
    pub to_uart: u32,
    pub from_uart: u32,
    pub uart_errors: u32,
}

pub enum End {
    /// User pressed the escape key.
    Escape,
    /// The terminal side closed (EOF).
    Eof,
}

/// Copy bytes both ways between `term` and the UART until the escape key
/// or EOF on the terminal side. Errors on `term` are returned; UART line
/// errors (framing, parity, overrun) are counted and skipped.
pub async fn bridge<T: Read + Write>(
    term: &mut T,
    port: &mut PortGuard<'_>,
    stats: &mut Stats,
) -> Result<End, T::Error> {
    let uart = &mut *port.uart;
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
                let data = &from_term[..n];
                let (data, escaped) = match data.iter().position(|&b| b == ESCAPE) {
                    Some(pos) => (&data[..pos], true),
                    None => (data, false),
                };
                if !data.is_empty() {
                    if uart.write_all(data).await.is_err() {
                        stats.uart_errors += 1;
                    } else {
                        stats.to_uart += data.len() as u32;
                    }
                }
                if escaped {
                    let _ = uart.flush().await;
                    return Ok(End::Escape);
                }
            }
            Either::Second(r) => match r {
                Ok(n) => {
                    term.write_all(&from_uart[..n]).await?;
                    stats.from_uart += n as u32;
                }
                Err(_) => stats.uart_errors += 1,
            },
        }
    }
}
