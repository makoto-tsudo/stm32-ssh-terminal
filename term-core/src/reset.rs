//! Why the MCU restarted, from the STM32H7 RCC_RSR flags (RM0433).

const BOR: u32 = 1 << 21;
const PIN: u32 = 1 << 22;
const POR: u32 = 1 << 23;
const SFT: u32 = 1 << 24;
const IWDG1: u32 = 1 << 26;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cause {
    PowerOn,
    Watchdog,
    Software,
    BrownOut,
    Pin,
    Other,
}

impl Cause {
    /// Every reset also pulls NRST and so sets the pin flag, and power-on
    /// sets brown-out too: the most telling flag wins.
    pub fn from_rsr(rsr: u32) -> Self {
        let has = |f| rsr & f != 0;
        if has(POR) {
            Cause::PowerOn
        } else if has(IWDG1) {
            Cause::Watchdog
        } else if has(SFT) {
            Cause::Software
        } else if has(BOR) {
            Cause::BrownOut
        } else if has(PIN) {
            Cause::Pin
        } else {
            Cause::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Cause::PowerOn => "power on",
            Cause::Watchdog => "watchdog (the firmware had stopped responding)",
            Cause::Software => "software (reboot command, crash or debugger)",
            Cause::BrownOut => "supply voltage dropped",
            Cause::Pin => "reset button or debugger",
            Cause::Other => "unknown",
        }
    }
}
