//! The `FLAZSH_HINTS` setting. Anything but `shadow` or `show` is off, so an unset
//! or mistyped value costs nothing.

/// How much of the hints engine runs, from the `FLAZSH_HINTS` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No hints computed, nothing logged.
    Off,
    /// Compute and log, display nothing.
    Shadow,
    /// Compute, log and display.
    Show,
}

/// Parse the `FLAZSH_HINTS` value; `shadow` and `show` pick those modes, anything else (or unset) is `Off`.
pub fn mode(value: Option<&str>) -> Mode {
    match value {
        Some("shadow") => Mode::Shadow,
        Some("show") => Mode::Show,
        _ => Mode::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shadow_and_show_switch_hints_on() {
        assert_eq!(mode(Some("shadow")), Mode::Shadow);
        assert_eq!(mode(Some("show")), Mode::Show);
        assert_eq!(mode(Some("off")), Mode::Off);
        assert_eq!(mode(Some("")), Mode::Off);
        assert_eq!(mode(Some("Show")), Mode::Off);
        assert_eq!(mode(None), Mode::Off);
    }
}
