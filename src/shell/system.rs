//! Board commands: status, who, uart, bridge, kbd, lcd, led, reboot.

use core::fmt::Write as _;

use embassy_time::{Instant, Timer};
use embedded_io_async::{Read, Write};
use term_core::serial::{ArgError, BAUD_MAX, BAUD_MIN};

use super::{Display, Flow, Term, Uptime, Who, net};
use crate::ctx::{Ctx, DRAIN_DELAY, MAX_SESSIONS};
use crate::keyboard::Layout;
use crate::local::{self, LcdState};
use crate::uart::{self, End, ESCAPE_NAME, OpenError, Owner, Stats};

pub(super) async fn cmd_status<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    out!(t, "board     NUCLEO-H753ZI, Cortex-M7 @ 400 MHz\n");
    out!(t, "firmware  {} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    out!(t, "uptime    {}\n", Uptime(Instant::now()));
    out!(t, "reset     {}\n", crate::watchdog::reset_cause().as_str());
    out!(t, "time      ");
    net::print_date(t, ctx).await?;
    net::print_net(t, ctx).await?;
    let n = ctx.sessions().iter().filter(|s| s.is_some()).count();
    out!(t, "sessions  {}/{}\n", n, MAX_SESSIONS);
    out!(t, "hostkey   {}\n", ctx.fingerprint.as_str());
    Ok(())
}

pub(super) async fn cmd_who<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    let now = Instant::now();
    for (slot, s) in ctx.sessions().iter().enumerate() {
        if let Some(s) = s {
            out!(t, "ssh{}  {:<10} ", slot, s.user.as_str());
            match s.remote {
                Some(r) => out!(t, "{:<22}", Display(r)),
                None => out!(t, "{:<22}", "?"),
            }
            out!(t, " {}\n", Uptime(Instant::from_ticks(now.as_ticks() - s.since.as_ticks())));
        }
    }
    Ok(())
}

pub(super) async fn cmd_uart<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    for port in ctx.ports {
        out!(t, "{:<6} {:<26} {:<14} ", port.name, port.pins, Display(port.config()));
        match port.owner() {
            Some(o) => out!(t, "in use by {}\n", o.as_str()),
            None => out!(t, "idle\n"),
        }
    }
    Ok(())
}

pub(super) async fn cmd_bridge<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    who: &Who<'_>,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<Flow, T::Error> {
    let Some(name) = args.next() else {
        out!(t, "usage: bridge <port> [baud] [8N1|8E1|8O1|8N2|7N1|7E1|7O1]   (see 'uart')\n");
        return Ok(Flow::Continue);
    };
    let Some(port) = ctx.port(name) else {
        out!(t, "bridge: unknown port '{}' (see 'uart')\n", name);
        return Ok(Flow::Continue);
    };
    let cfg = match port.config().with_args(args) {
        Ok(c) => c,
        Err(ArgError::Bad(a)) => {
            out!(t, "bridge: bad argument '{}'\n", a);
            return Ok(Flow::Continue);
        }
        Err(ArgError::BaudRange) => {
            out!(t, "bridge: baud rate out of range ({}..{})\n", BAUD_MIN, BAUD_MAX);
            return Ok(Flow::Continue);
        }
    };

    let mut owner = Owner::new();
    let _ = write!(owner, "{}@{}", who.user, who.tty);
    let mut guard = match port.open(&owner, cfg).await {
        Ok(g) => g,
        Err(OpenError::Busy(o)) => {
            out!(t, "bridge: {} is busy (used by {})\n", port.name, o.as_str());
            return Ok(Flow::Continue);
        }
        Err(OpenError::BadConfig) => {
            out!(t, "bridge: {} not supported by {}\n", Display(cfg), port.name);
            return Ok(Flow::Continue);
        }
    };

    out!(t, "Connected to {} ({}, {}). Press {} to return.\n", port.name, port.pins, Display(cfg), ESCAPE_NAME);
    let mut stats = Stats::default();
    let end = uart::bridge(&mut *t, &mut guard, &mut stats).await;
    drop(guard);
    let end = end?;
    // The device may have left terminal modes set.
    t.restore_modes().await?;

    out!(t, "\n[{} closed: {} bytes received, {} bytes sent]\n", port.name, stats.from_uart, stats.to_uart);
    Ok(match end {
        End::Escape { unused } => {
            // Keys typed after Ctrl-] go to the shell.
            t.unread(unused);
            Flow::Continue
        }
        End::Eof => Flow::Exit,
    })
}

pub(super) async fn cmd_kbd<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, arg: Option<&str>) -> Result<(), T::Error> {
    let new = match arg {
        Some("us") => Some(Layout::Us),
        Some("jp" | "jis") => Some(Layout::Jis),
        Some(_) => {
            out!(t, "usage: kbd [us|jp]\n");
            return Ok(());
        }
        None => None,
    };
    if let Some(l) = new {
        let r = ctx.config.set(|s| s.kbd_jis = l == Layout::Jis).await;
        // Applied only once saved, like every other setting.
        if r.is_ok() {
            local::set_layout(l);
        }
        t.saved(r).await?;
    }
    let s = local::kbd_stats();
    let layout = if local::layout() == Layout::Jis { "jp" } else { "us" };
    out!(t, "layout {}, {} reports, {} errors, {} resyncs\n", layout, s.reports, s.errors, s.resyncs);
    Ok(())
}

pub(super) async fn cmd_lcd<T: Write>(t: &mut Term<'_, T>) -> Result<(), T::Error> {
    let state = match local::lcd_state() {
        LcdState::Ok => "detected, 800x480, 100x30 text",
        LcdState::Absent => "not detected at boot (check wiring, then reboot)",
        LcdState::Lost => "stopped answering (check wiring and power; retrying)",
    };
    out!(t, "RA8875 {}\n", state);
    let f = local::font();
    out!(t, "font   {} full-width + {} half-width glyphs\n", f.wide_len(), f.narrow_len());
    Ok(())
}

pub(super) async fn cmd_led<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, arg: Option<&str>) -> Result<(), T::Error> {
    if !matches!(arg, None | Some("on" | "off" | "toggle")) {
        out!(t, "usage: led [on|off|toggle]\n");
        return Ok(());
    }
    let state = ctx.led.lock(|l| {
        let mut l = l.borrow_mut();
        match arg {
            Some("on") => l.set_high(),
            Some("off") => l.set_low(),
            Some("toggle") => l.toggle(),
            _ => {}
        }
        l.is_set_high()
    });
    out!(t, "LD3 {}\n", if state { "on" } else { "off" });
    Ok(())
}

pub(super) async fn cmd_reboot<T: Write>(t: &mut Term<'_, T>) -> Result<(), T::Error> {
    t.write_str("rebooting...\n").await?;
    // Let the message go out before resetting.
    Timer::after(DRAIN_DELAY).await;
    cortex_m::peripheral::SCB::sys_reset();
}
