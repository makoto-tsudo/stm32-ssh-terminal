use term_core::reset::Cause;

/// Several flags are set at once: power-on also sets brown-out and pin,
/// the watchdog and software resets also set pin.
#[test]
fn most_telling_flag_wins() {
    assert_eq!(Cause::from_rsr(0x00FE_0000), Cause::PowerOn);
    assert_eq!(Cause::from_rsr(0x0442_0000), Cause::Watchdog);
    assert_eq!(Cause::from_rsr(0x0142_0000), Cause::Software);
    assert_eq!(Cause::from_rsr(0x0062_0000), Cause::BrownOut);
    assert_eq!(Cause::from_rsr(0x0042_0000), Cause::Pin);
    assert_eq!(Cause::from_rsr(0), Cause::Other);
}
