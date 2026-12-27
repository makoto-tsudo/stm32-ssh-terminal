//! STM32H753 SSH terminal.
//!
//! Phase 1: RMII Ethernet, DHCPv4, ping reply.
//! Phase 2: SSH server (sunset) with password auth and a built-in shell.
//! Phase 5: stand-alone terminal: RA8875 800x480 LCD + USB keyboard via CH9350L.
//! Phase 4: SSH client (`ssh user@host`), public key auth, settings in flash.
//! Phase 3: UART bridge (`bridge uart6 115200`) and a local console on the
//!          ST-LINK virtual COM port (USART3).
//!
//! LEDs: LD1 (green) heartbeat, LD2 (yellow) IPv4 up, LD3 (red) user (`led` cmd).

#![no_std]
#![no_main]

mod client;
mod clock;
mod config;
mod ctx;
mod duplex;
mod local;
mod ra8875;
mod hostkey;
mod rng;
mod shell;
mod ssh;
mod storage;
mod uart;
mod watchdog;

use term_core::{ch9350, codec, jfont, keyboard, netcfg, sntp, vt};

use defmt::{info, unwrap, warn};
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_net::{Stack, StackResources};
use embassy_stm32::eth::{Ethernet, GenericPhy, PacketQueue, Sma, StationManagement};
use embassy_stm32::flash::Flash;
use embassy_stm32::gpio::{Input, Level, Output, Pull, Speed};
use embassy_stm32::peripherals::{ETH, ETH_SMA, RNG, UART4, USART2, USART3, USART6};
use embassy_stm32::spi::Spi;
use embassy_stm32::rng::Rng;
use embassy_stm32::usart::{BufferedInterruptHandler, BufferedUart};
use embassy_stm32::{Config, bind_interrupts, eth, pac, uid};
use embassy_time::Timer;
use panic_probe as _;
use static_cell::StaticCell;

use crate::ctx::{Ctx, MAX_SESSIONS};
use crate::uart::{LineConfig, Port};

/// Panics (panic-probe ends in `udf`) and bus faults end up here. Restart,
/// so that a board without anyone near it comes back; with a debugger
/// attached, stay here for it to look at. (If it is not really there any
/// more - probe-rs leaves the core marked as being debugged - the watchdog
/// ends the wait. It does not count while a debugger holds the core.)
///
/// No logging: the fault may have hit inside defmt, and a second fault in
/// this handler would lock up the core.
#[cortex_m_rt::exception(trampoline = false)]
unsafe fn HardFault() -> ! {
    watchdog::run_after_reset();
    if cortex_m::peripheral::DCB::is_debugger_attached() {
        loop {
            cortex_m::asm::nop();
        }
    }
    // About a second at 400 MHz: no tight reset loop if it faults at boot.
    cortex_m::asm::delay(400_000_000);
    cortex_m::peripheral::SCB::sys_reset()
}

bind_interrupts!(struct Irqs {
    ETH => eth::InterruptHandler;
    HASH_RNG => embassy_stm32::rng::InterruptHandler<RNG>;
    USART2 => BufferedInterruptHandler<USART2>;
    USART3 => BufferedInterruptHandler<USART3>;
    USART6 => BufferedInterruptHandler<USART6>;
    UART4 => BufferedInterruptHandler<UART4>;
});

type Device = Ethernet<'static, ETH, GenericPhy<Sma<'static, ETH_SMA>>>;

/// Let the PHY offer only 100 Mbps full duplex, and negotiate again.
///
/// embassy-stm32 fixes the MAC to that mode but leaves the PHY offering
/// all modes: with a 10 Mbps or half-duplex partner the link came up and
/// no (or hardly any) traffic got through. Now such a link stays down.
fn advertise_100_full(device: &mut Device) {
    // IEEE 802.3 clause 22 registers.
    const BCR: u8 = 0;
    const ID1: u8 = 2;
    const ADVERTISE: u8 = 4;
    const BCR_100M: u16 = 1 << 13;
    const BCR_AUTONEG: u16 = 1 << 12;
    const BCR_RESTART_AUTONEG: u16 = 1 << 9;
    const ADVERTISE_100_FULL: u16 = 1 << 8;
    const ADVERTISE_802_3: u16 = 1;

    let sma = device.phy_mut().station_management();
    // The first address that answers, as `GenericPhy` picks it (no answer
    // reads as all ones).
    let Some(addr) = (0..32).find(|&a| sma.smi_read(a, ID1) != 0xFFFF) else {
        warn!("Ethernet PHY not found: link modes not restricted");
        return;
    };
    sma.smi_write(addr, ADVERTISE, ADVERTISE_100_FULL | ADVERTISE_802_3);
    sma.smi_write(addr, BCR, BCR_100M | BCR_AUTONEG | BCR_RESTART_AUTONEG);
}

/// DHCP + DNS + SSH sessions + SSH client, ping, nslookup or nc + NTP (UDP) + spare.
/// Sockets in use at most: DNS 1 + DHCP 1 + SSH server 2 + one of these
/// commands in each of 4 shells (two SSH sessions, console, LCD) + NTP 1 = 9, plus one spare.
/// Running out panics inside smoltcp.
const SOCKETS: usize = 10;

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, Device>) -> ! {
    runner.run().await
}

/// Blinks LD1 and tells the watchdog that the tasks still get their turn.
#[embassy_executor::task]
async fn heartbeat_task(mut led: Output<'static>) -> ! {
    loop {
        led.toggle();
        watchdog::pet();
        Timer::after_millis(500).await;
    }
}

#[embassy_executor::task]
async fn link_task(stack: Stack<'static>, mut led: Output<'static>) -> ! {
    loop {
        stack.wait_config_up().await;
        led.set_high();
        if let Some(cfg) = stack.config_v4() {
            info!("IPv4 up: {} gw={:?}  ->  ssh <user>@{}", cfg.address, cfg.gateway, cfg.address.address());
        }
        stack.wait_config_down().await;
        led.set_low();
        warn!("IPv4 down (link lost, DHCP lease expired or address changed)");
    }
}

/// TX buffer of the bridge UARTs (see `uart::Paced`).
const PORT_TX_BUF: usize = 1024;
/// TX buffer of the console UART (see `uart::Paced`).
const CONSOLE_TX_BUF: usize = 1024;

/// Local console on the ST-LINK virtual COM port (USART3, 115200 8N1).
/// No login: physical USB access already implies SWD (full) access.
#[embassy_executor::task]
async fn console_task(ctx: &'static Ctx, mut uart: BufferedUart<'static>) -> ! {
    let who = shell::Who { user: "console", tty: "console", cols: shell::REMOTE_COLS, rows: shell::REMOTE_ROWS };
    // Paced: see uart::Paced (output would otherwise stall past 1 KiB).
    let mut io = uart::Paced::new(&mut uart, CONSOLE_TX_BUF);
    loop {
        if let Err(e) = shell::run_interactive(&mut io, ctx, &who).await {
            warn!("console: {:?}", e);
        }
        Timer::after_millis(100).await;
    }
}

/// Locally administered unicast MAC derived from the chip's 96-bit unique ID.
fn mac_from_uid() -> [u8; 6] {
    let id = uid::uid();
    let mut m = [0u8; 5];
    for (i, b) in id.iter().enumerate() {
        m[i % 5] ^= *b;
    }
    [0x02, m[0], m[1], m[2], m[3], m[4]]
}

#[embassy_executor::main]
async fn main(spawner: Spawner) -> ! {
    let mut config = Config::default();
    {
        use embassy_stm32::rcc::*;
        config.rcc.hsi = Some(HSIPrescaler::DIV1); // 64 MHz
        config.rcc.csi = true;
        config.rcc.hsi48 = Some(Default::default()); // RNG clock
        config.rcc.pll1 = Some(Pll {
            source: PllSource::HSI,
            prediv: PllPreDiv::DIV4, // 16 MHz
            mul: PllMul::MUL50,      // 800 MHz VCO
            divp: Some(PllDiv::DIV2), // 400 MHz
            // 100 MHz: SPI1 (RA8875) takes its kernel clock from PLL1_Q
            // (the reset value of SPI123SEL); without it Spi::new panics.
            divq: Some(PllDiv::DIV8),
            divr: None,
        });
        config.rcc.sys = Sysclk::PLL1_P; // 400 MHz
        config.rcc.ahb_pre = AHBPrescaler::DIV2; // 200 MHz
        config.rcc.apb1_pre = APBPrescaler::DIV2; // 100 MHz
        config.rcc.apb2_pre = APBPrescaler::DIV2;
        config.rcc.apb3_pre = APBPrescaler::DIV2;
        config.rcc.apb4_pre = APBPrescaler::DIV2;
        config.rcc.voltage_scale = VoltageScale::Scale1;
    }
    let p = embassy_stm32::init(config);
    info!("stm32-ssh-terminal {} starting", env!("CARGO_PKG_VERSION"));
    // Early, so that it also covers the rest of the start.
    watchdog::start(p.IWDG1);

    // NUCLEO-H753ZI: LD1 PB0 green, LD2 PE1 yellow, LD3 PB14 red, B1 PC13.
    let led_heartbeat = Output::new(p.PB0, Level::Low, Speed::Low);
    let led_link = Output::new(p.PE1, Level::Low, Speed::Low);
    let led_user = Output::new(p.PB14, Level::Low, Speed::Low);
    let button = Input::new(p.PC13, Pull::None); // external pull-down on board

    // Hardware RNG: global source for getrandom (SSH crypto) and the IP stack seed.
    rng::init(Rng::new(p.RNG, Irqs));
    let seed = u64::from_le_bytes(rng::bytes());

    // SSH host key and settings (two copies in the last two flash sectors).
    let (settings, hostkey) = config::Store::open(Flash::new_blocking(p.FLASH));
    info!("SSH host key: ssh-ed25519 {}", hostkey.fingerprint.as_str());
    let (pw_in_flash, pw_auth, kbd_jis) = settings.with(|s| (s.password.is_some(), s.password_auth, s.kbd_jis));
    ctx::set_hostname(&settings.with(|s| s.hostname.clone()));
    info!("hostname: {}", ctx::hostname().as_str());
    local::set_layout(if kbd_jis { keyboard::Layout::Jis } else { keyboard::Layout::Us });
    if ssh::DEFAULT_PASSWORD && !pw_in_flash && pw_auth {
        warn!("using the DEFAULT build-time password. Change it with 'passwd' or rebuild with SSH_PASSWORD!");
    }

    let mac = mac_from_uid();
    info!("MAC {=[u8]:02x}", mac);

    // NUCLEO-H753ZI RMII pinout (solder bridges in default state).
    static PACKETS: StaticCell<PacketQueue<4, 4>> = StaticCell::new();
    let mut device = Ethernet::new(
        PACKETS.init(PacketQueue::<4, 4>::new()),
        p.ETH,
        Irqs,
        p.PA1,  // REF_CLK
        p.PA7,  // CRS_DV
        p.PC4,  // RXD0
        p.PC5,  // RXD1
        p.PG13, // TXD0
        p.PB13, // TXD1
        p.PG11, // TX_EN
        mac,
        p.ETH_SMA,
        p.PA2, // MDIO
        p.PC1, // MDC
    );
    advertise_100_full(&mut device);

    // Static address from flash, unless B1 is held at boot (recovery: DHCP).
    let mut static_ip = settings.with(|s| s.ip.clone());
    if static_ip.is_some() && button.is_high() {
        warn!("B1 held at boot: ignoring the static IP setting, using DHCP");
        static_ip = None;
    }
    if let Some(ip) = &static_ip {
        info!("IPv4: static {}", defmt::Display2Format(ip));
    }
    ctx::set_net_static(static_ip.is_some());
    let mut net_config = embassy_net::Config::default();
    net_config.ipv4 = ctx::ipv4_config(static_ip.as_ref());

    static RESOURCES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(device, net_config, RESOURCES.init(StackResources::new()), seed);

    // UART ports for `bridge`. RX buffers are large so a busy SSH link
    // does not immediately overrun at high baud rates.
    let line = LineConfig::DEFAULT;
    static U6_TX: StaticCell<[u8; PORT_TX_BUF]> = StaticCell::new();
    static U6_RX: StaticCell<[u8; 4096]> = StaticCell::new();
    let uart6 = unwrap!(BufferedUart::new(
        p.USART6,
        p.PG9,  // RX  (morpho CN11 pin 63)
        p.PG14, // TX  (morpho CN12 pin 61, also Zio D4 on CN10)
        U6_TX.init([0; PORT_TX_BUF]),
        U6_RX.init([0; 4096]),
        Irqs,
        uart::usart_config(line),
    ));
    static U2_TX: StaticCell<[u8; PORT_TX_BUF]> = StaticCell::new();
    static U2_RX: StaticCell<[u8; 4096]> = StaticCell::new();
    let uart2 = unwrap!(BufferedUart::new(
        p.USART2,
        p.PD6, // RX  (Zio CN9 pin 4)
        p.PD5, // TX  (Zio CN9 pin 6)
        U2_TX.init([0; PORT_TX_BUF]),
        U2_RX.init([0; 4096]),
        Irqs,
        uart::usart_config(line),
    ));
    static PORTS: StaticCell<[Port; 2]> = StaticCell::new();
    let ports: &'static [Port] = PORTS.init([
        Port::new("uart6", "TX=PG14(CN12-61/D4) RX=PG9(CN11-63)", uart6, pac::USART6, PORT_TX_BUF, line),
        Port::new("uart2", "TX=PD5(CN9-6) RX=PD6(CN9-4)", uart2, pac::USART2, PORT_TX_BUF, line),
    ]);

    // ST-LINK VCP console (USART3 PD8/PD9).
    static U3_TX: StaticCell<[u8; CONSOLE_TX_BUF]> = StaticCell::new();
    static U3_RX: StaticCell<[u8; 256]> = StaticCell::new();
    let console = unwrap!(BufferedUart::new(
        p.USART3,
        p.PD9, // RX
        p.PD8, // TX
        U3_TX.init([0; CONSOLE_TX_BUF]),
        U3_RX.init([0; 256]),
        Irqs,
        uart::usart_config(line),
    ));

    // Phase 5: RA8875 on SPI1 (Arduino D13/D12/D11, CS=D10, RESET=D9).
    let lcd_spi = Spi::new_blocking(
        p.SPI1,
        p.PA5, // SCK  (D13)
        p.PB5, // MOSI (D11)
        p.PA6, // MISO (D12)
        embassy_stm32::spi::Config::default(),
    );
    let lcd_cs = Output::new(p.PD14, Level::High, Speed::VeryHigh); // D10
    let lcd_reset = Output::new(p.PD15, Level::High, Speed::Low); // D9

    // CH9350L keyboard bridge on UART4 (RX=PD0 CN9 pin 25, TX=PD1 CN9 pin 27).
    static U4_TX: StaticCell<[u8; 64]> = StaticCell::new();
    static U4_RX: StaticCell<[u8; 512]> = StaticCell::new();
    let kbd_uart = unwrap!(BufferedUart::new(
        p.UART4,
        p.PD0, // RX  <- CH9350L TX
        p.PD1, // TX  -> CH9350L RX
        U4_TX.init([0; 64]),
        U4_RX.init([0; 512]),
        Irqs,
        uart::usart_config(line),
    ));

    static CTX: StaticCell<Ctx> = StaticCell::new();
    let ctx: &'static Ctx = CTX.init(Ctx::new(
        stack,
        mac,
        hostkey.key,
        hostkey.fingerprint,
        led_user,
        button,
        ports,
        settings,
    ));

    spawner.spawn(unwrap!(net_task(runner)));
    spawner.spawn(unwrap!(heartbeat_task(led_heartbeat)));
    spawner.spawn(unwrap!(link_task(stack, led_link)));
    spawner.spawn(unwrap!(ctx::net_change_task(ctx)));
    spawner.spawn(unwrap!(ctx::reboot_task()));
    for slot in 0..MAX_SESSIONS {
        spawner.spawn(unwrap!(ssh::ssh_task(ctx, slot)));
    }
    info!("SSH server: port 22, {} sessions", MAX_SESSIONS);
    spawner.spawn(unwrap!(console_task(ctx, console)));
    spawner.spawn(unwrap!(clock::ntp_task(ctx)));
    info!("console on ST-LINK VCP (USART3, 115200 8N1)");
    spawner.spawn(unwrap!(local::lcd_task(ctx, lcd_spi, lcd_cs, lcd_reset)));
    spawner.spawn(unwrap!(local::ch9350_task(kbd_uart)));

    loop {
        Timer::after_secs(3600).await;
    }
}
