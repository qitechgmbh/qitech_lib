/// Shared rising-edge error reset pulse helper for Beckhoff `EL70xx` stepper terminals.
///
/// Beckhoff `7010:02` (Reset) triggers on rising edges (`0 -> 1`). While `stm_status.error`
/// stays asserted, this emits up to [`Self::MAX_AUTO_RESET_ATTEMPTS`] single-cycle rising-edge
/// pulses spaced by [`Self::PERIOD_CYCLES`] cycles (50 ms at 1 kHz, giving the terminal firmware
/// time to clear or re-latch `stm_status.error` between edges) and then stops auto-retrying so
/// hard faults (overcurrent/overtemperature) are not repeatedly re-energized. The attempt
/// budget resets once `stm_status.error` clears or an explicit manual reset is issued.
#[derive(Debug, Clone, Default)]
pub(crate) struct El70xxErrorReset {
    manual_reset: bool,
    error_reset_cycle: u8,
    attempts_in_episode: u8,
}

impl El70xxErrorReset {
    pub(crate) const PERIOD_CYCLES: u8 = 50;
    pub(crate) const MAX_AUTO_RESET_ATTEMPTS: u8 = 3;

    pub(crate) fn set_manual(&mut self, reset: bool) {
        self.manual_reset = reset;
        if reset {
            self.error_reset_cycle = 0;
            self.attempts_in_episode = 0;
        }
    }

    pub(crate) const fn manual(&self) -> bool {
        self.manual_reset
    }

    pub(crate) fn next_reset_bit(&mut self, error: bool) -> bool {
        let auto_reset = if error {
            let pulse = self.error_reset_cycle == 0
                && self.attempts_in_episode < Self::MAX_AUTO_RESET_ATTEMPTS;
            if pulse {
                self.attempts_in_episode = self.attempts_in_episode.saturating_add(1);
            }
            self.error_reset_cycle = (self.error_reset_cycle + 1) % Self::PERIOD_CYCLES;
            pulse
        } else {
            self.error_reset_cycle = 0;
            self.attempts_in_episode = 0;
            false
        };
        self.manual_reset || auto_reset
    }
}

#[cfg(test)]
mod tests {
    use super::El70xxErrorReset;
    use crate::beckhoff_modules::{
        el7031_0030::EL7031_0030, el7037::EL7037, el7041_0052::EL7041_0052,
    };
    use qitech_lib_ethercat_hal::device::NewEthercatDevice;
    use qitech_lib_ethercat_hal::io::stepper_velocity_el70x1::{
        StepperVelocityEL70x1Device, StepperVelocityEL70x1Output,
    };
    use qitech_lib_ethercat_hal::pdo::PredefinedPdoAssignment;

    #[test]
    fn auto_reset_pulses_bounded_three_times_and_resets_after_error_clears() {
        let mut reset = El70xxErrorReset::default();
        assert!(!reset.next_reset_bit(false));

        let period = usize::from(El70xxErrorReset::PERIOD_CYCLES);
        let max = usize::from(El70xxErrorReset::MAX_AUTO_RESET_ATTEMPTS);
        for cycle in 0..(period * (max + 1) + 1) {
            let expected = cycle % period == 0 && (cycle / period) < max;
            assert_eq!(reset.next_reset_bit(true), expected, "cycle {cycle}");
        }

        // Clearing the error resets the attempt budget so the next fault pulses immediately.
        assert!(!reset.next_reset_bit(false));
        assert!(reset.next_reset_bit(true));
        assert!(!reset.next_reset_bit(true));
    }

    #[test]
    fn manual_reset_overrides_auto_pulse_and_rearms_budget() {
        let mut reset = El70xxErrorReset::default();
        for _ in 0..(usize::from(El70xxErrorReset::PERIOD_CYCLES) * 4) {
            _ = reset.next_reset_bit(true);
        }
        assert!(!reset.next_reset_bit(true));

        // Holding manual reset while error is active keeps bit high; releasing re-arms auto pulses.
        reset.set_manual(true);
        assert!(reset.manual());
        assert!(reset.next_reset_bit(true));
        assert!(reset.next_reset_bit(false));
        reset.set_manual(false);
        assert!(!reset.next_reset_bit(false));
        assert!(reset.next_reset_bit(true));
    }

    #[test]
    fn all_el70xx_variants_avoid_rmw_reset_latch_and_resolve_is_bus_operational_unambiguously() {
        fn check_variant<D: StepperVelocityEL70x1Device>(
            dev: &mut D,
            set_err: impl Fn(&mut D, bool),
            get_ctrl_reset: impl Fn(&D) -> bool,
        ) {
            dev.set_output(
                0,
                StepperVelocityEL70x1Output {
                    velocity: 100,
                    enable: true,
                    reduce_torque: false,
                    reset: false,
                    set_counter: None,
                },
            )
            .expect("valid port 0");

            set_err(dev, true);
            dev.output_pre_process().expect("pulse cycle");
            assert!(get_ctrl_reset(dev));
            // RMW setter during active auto-pulse must NOT latch reset high on the next cycle.
            dev.set_enabled(0, true);
            dev.output_pre_process().expect("post-pulse cycle");
            assert!(!get_ctrl_reset(dev));

            // Method-syntax call must compile without E0034 ambiguity on both concrete and &dyn.
            dev.set_bus_operational(false);
            assert!(!dev.is_bus_operational());
            let dyn_dev: &dyn StepperVelocityEL70x1Device = dev;
            assert!(!dyn_dev.is_bus_operational());
            dev.set_bus_operational(true);
            assert!(dev.is_bus_operational());
        }

        let mut d0030 = EL7031_0030::new();
        d0030.configuration.stm_features.operation_mode =
            qitech_lib_ethercat_hal::shared_config::el70x1::EL70x1OperationMode::DirectVelocity;
        d0030.configuration.pdo_assignment =
            crate::beckhoff_modules::el7031_0030::pdo::EL7031_0030PredefinedPdoAssignment::VelocityControlCompact;
        d0030.txpdo = d0030.configuration.pdo_assignment.txpdo_assignment();
        d0030.rxpdo = d0030.configuration.pdo_assignment.rxpdo_assignment();
        check_variant(
            &mut d0030,
            |d, e| d.txpdo.stm_status.as_mut().unwrap().error = e,
            |d| d.rxpdo.stm_control.as_ref().unwrap().reset,
        );

        let mut d7041 = EL7041_0052::new();
        d7041.configuration.stm_features.operation_mode =
            qitech_lib_ethercat_hal::shared_config::el70x1::EL70x1OperationMode::DirectVelocity;
        check_variant(
            &mut d7041,
            |d, e| d.txpdo.stm_status.as_mut().unwrap().error = e,
            |d| d.rxpdo.stm_control.as_ref().unwrap().reset,
        );

        let mut d7037 = EL7037::new();
        d7037.configuration.stm_features.operation_mode =
            qitech_lib_ethercat_hal::shared_config::el70x7::EL70x1OperationMode::DirectVelocity;
        check_variant(
            &mut d7037,
            |d, e| d.txpdo.stm_status.as_mut().unwrap().error = e,
            |d| d.rxpdo.stm_control.as_ref().unwrap().reset,
        );
    }
}
