/// Shared rising-edge error reset pulse helper for Beckhoff `EL70xx` stepper terminals.
///
/// Beckhoff `7010:02` (Reset) triggers on rising edges (`0 -> 1`). On persistent errors this
/// pulses high for 1 cycle every [`Self::PERIOD_CYCLES`] cycles (~20 Hz at 1 kHz) while
/// preserving explicit manual reset requests.
#[derive(Debug, Clone, Default)]
pub(crate) struct El70xxErrorReset {
    manual_reset: bool,
    error_reset_cycle: u8,
}

impl El70xxErrorReset {
    pub(crate) const PERIOD_CYCLES: u8 = 50;

    pub(crate) fn set_manual(&mut self, reset: bool) {
        self.manual_reset = reset;
    }

    pub(crate) const fn manual(&self) -> bool {
        self.manual_reset
    }

    pub(crate) fn next_reset_bit(&mut self, error: bool) -> bool {
        let auto_reset = if error {
            let pulse = self.error_reset_cycle == 0;
            self.error_reset_cycle = (self.error_reset_cycle + 1) % Self::PERIOD_CYCLES;
            pulse
        } else {
            self.error_reset_cycle = 0;
            false
        };
        self.manual_reset || auto_reset
    }
}

#[cfg(test)]
mod tests {
    use super::El70xxErrorReset;

    #[test]
    fn pulses_periodically_on_persistent_error_and_preserves_manual_reset() {
        let mut reset = El70xxErrorReset::default();
        assert!(!reset.next_reset_bit(false));

        // Persistent error pulses on cycle 0 and again at PERIOD_CYCLES (~20 Hz).
        for cycle in 0..=El70xxErrorReset::PERIOD_CYCLES {
            let expected = cycle == 0 || cycle == El70xxErrorReset::PERIOD_CYCLES;
            assert_eq!(reset.next_reset_bit(true), expected, "cycle {cycle}");
        }

        // Clearing error resets the phase so the next error pulses immediately.
        assert!(!reset.next_reset_bit(false));
        assert!(reset.next_reset_bit(true));

        // Manual reset stays asserted without error and clears when released.
        assert!(!reset.next_reset_bit(false));
        reset.set_manual(true);
        assert!(reset.manual());
        assert!(reset.next_reset_bit(false));
        reset.set_manual(false);
        assert!(!reset.next_reset_bit(false));
    }
}
