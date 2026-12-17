use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetPhase {
    Idle,
    High { since: Instant },
    Low { since: Instant },
    ManualCooldown { since: Instant },
}

/// Shared wall-clock rising-edge error reset helper for Beckhoff `EL70xx` stepper terminals.
///
/// Beckhoff `7010:02` (Reset) triggers on rising edges (`0 -> 1`). Because application runtimes
/// (such as `qitech_framework` at `100 µs` ticks) publish RxPDOs into a triple-buffer faster than
/// the `1 ms` EtherCAT bus cycle, each rising edge is held high for [`Self::PULSE_HIGH_DURATION`]
/// (10 ms, spanning multiple bus cycles) followed by [`Self::PULSE_LOW_DURATION`] (50 ms) low.
///
/// At most [`Self::MAX_AUTO_RESET_ATTEMPTS`] automatic pulses are emitted per fault episode. To
/// prevent endless re-energization of flapping hard faults (short circuit / overcurrent that
/// briefly clears `stm_status.error` on reset and trips again), the attempt budget only resets
/// after [`Self::HEALTHY_REARM_DURATION`] (5 s) of continuous `error == false` while operational,
/// or after an explicit manual reset. Auto-reset pauses while `!bus_operational`.
#[derive(Debug, Clone)]
pub(crate) struct El70xxErrorReset {
    manual_reset: bool,
    phase: ResetPhase,
    attempts_in_episode: u8,
    healthy_since: Option<Instant>,
    exhausted_logged: bool,
}

impl Default for El70xxErrorReset {
    fn default() -> Self {
        Self {
            manual_reset: false,
            phase: ResetPhase::Idle,
            attempts_in_episode: 0,
            healthy_since: None,
            exhausted_logged: false,
        }
    }
}

impl El70xxErrorReset {
    pub(crate) const PULSE_HIGH_DURATION: Duration = Duration::from_millis(10);
    pub(crate) const PULSE_LOW_DURATION: Duration = Duration::from_millis(50);
    pub(crate) const HEALTHY_REARM_DURATION: Duration = Duration::from_secs(5);
    pub(crate) const MAX_AUTO_RESET_ATTEMPTS: u8 = 3;

    pub(crate) fn set_manual(&mut self, reset: bool) {
        self.manual_reset = reset;
        if reset {
            self.attempts_in_episode = 0;
            self.healthy_since = None;
            self.exhausted_logged = false;
        }
    }

    pub(crate) const fn manual(&self) -> bool {
        self.manual_reset
    }

    #[cfg(test)]
    pub(crate) const fn is_exhausted(&self) -> bool {
        self.attempts_in_episode >= Self::MAX_AUTO_RESET_ATTEMPTS && self.exhausted_logged
    }

    pub(crate) fn next_reset_bit(&mut self, error: bool, bus_operational: bool) -> bool {
        self.next_reset_bit_at(error, bus_operational, Instant::now())
    }

    pub(crate) fn next_reset_bit_at(
        &mut self,
        error: bool,
        bus_operational: bool,
        now: Instant,
    ) -> bool {
        if self.manual_reset {
            self.attempts_in_episode = 0;
            self.healthy_since = None;
            self.exhausted_logged = false;
            self.phase = ResetPhase::ManualCooldown { since: now };
            return true;
        }

        if !bus_operational {
            self.healthy_since = None;
            if matches!(self.phase, ResetPhase::High { .. }) {
                self.phase = ResetPhase::Idle;
            }
            return false;
        }

        if !error {
            let healthy_start = *self.healthy_since.get_or_insert(now);
            if now.saturating_duration_since(healthy_start) >= Self::HEALTHY_REARM_DURATION {
                self.attempts_in_episode = 0;
                self.exhausted_logged = false;
            }
            match self.phase {
                ResetPhase::High { .. } => {
                    self.phase = ResetPhase::Low { since: now };
                }
                ResetPhase::Low { since } | ResetPhase::ManualCooldown { since }
                    if now.saturating_duration_since(since) >= Self::PULSE_LOW_DURATION =>
                {
                    self.phase = ResetPhase::Idle;
                }
                _ => {}
            }
            return false;
        }

        self.healthy_since = None;
        match self.phase {
            ResetPhase::High { since } => {
                if now.saturating_duration_since(since) < Self::PULSE_HIGH_DURATION {
                    return true;
                }
                self.phase = ResetPhase::Low { since: now };
                return false;
            }
            ResetPhase::Low { since } | ResetPhase::ManualCooldown { since } => {
                if now.saturating_duration_since(since) < Self::PULSE_LOW_DURATION {
                    return false;
                }
                self.phase = ResetPhase::Idle;
            }
            ResetPhase::Idle => {}
        }

        if self.attempts_in_episode < Self::MAX_AUTO_RESET_ATTEMPTS {
            self.attempts_in_episode = self.attempts_in_episode.saturating_add(1);
            self.phase = ResetPhase::High { since: now };
            true
        } else {
            if !self.exhausted_logged {
                self.exhausted_logged = true;
                tracing::warn!(
                    attempts = self.attempts_in_episode,
                    "EL70xx auto-reset attempts exhausted; manual reset required"
                );
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use bitvec::order::Lsb0;
    use bitvec::view::BitView;
    use qitech_lib_ethercat_hal::device::NewEthercatDevice;
    use qitech_lib_ethercat_hal::io::stepper_velocity_el70x1::{
        StepperVelocityEL70x1Device, StepperVelocityEL70x1Output,
    };
    use qitech_lib_ethercat_hal::pdo::PredefinedPdoAssignment;

    use super::El70xxErrorReset;
    use crate::beckhoff_modules::{
        el7031_0030::EL7031_0030, el7037::EL7037, el7041_0052::EL7041_0052,
    };

    #[test]
    fn high_pulse_survives_100us_app_ticks_and_caps_at_three_attempts() {
        let mut reset = El70xxErrorReset::default();
        let t0 = Instant::now();
        assert!(!reset.next_reset_bit_at(false, true, t0));

        // Simulate 100 us app ticks sampled every 1 ms by the EtherCAT bus over 400 ms.
        let mut bus_rising_edges = 0u32;
        let mut prev_bus_bit = false;
        let mut last_published_bit = false;
        for tick in 0..4_000u64 {
            let now = t0 + Duration::from_micros(tick * 100);
            last_published_bit = reset.next_reset_bit_at(true, true, now);
            if tick % 10 == 9 {
                if last_published_bit && !prev_bus_bit {
                    bus_rising_edges += 1;
                }
                prev_bus_bit = last_published_bit;
            }
        }
        assert_eq!(
            bus_rising_edges,
            u32::from(El70xxErrorReset::MAX_AUTO_RESET_ATTEMPTS)
        );
        assert!(!last_published_bit);
        assert!(reset.is_exhausted());

        // Short healthy period (< 5 s) does NOT re-arm; full 5 s healthy period does.
        let t_clear = t0 + Duration::from_millis(500);
        assert!(!reset.next_reset_bit_at(false, true, t_clear));
        assert!(!reset.next_reset_bit_at(false, true, t_clear + Duration::from_secs(4)));
        assert!(!reset.next_reset_bit_at(true, true, t_clear + Duration::from_millis(4_100)));

        let t_healthy = t_clear + Duration::from_secs(5);
        assert!(!reset.next_reset_bit_at(false, true, t_healthy));
        assert!(!reset.next_reset_bit_at(
            false,
            true,
            t_healthy + El70xxErrorReset::HEALTHY_REARM_DURATION
        ));
        assert!(!reset.is_exhausted());
        assert!(reset.next_reset_bit_at(
            true,
            true,
            t_healthy + El70xxErrorReset::HEALTHY_REARM_DURATION + Duration::from_millis(1)
        ));
    }

    #[test]
    fn flapping_hard_fault_is_bounded_and_non_operational_bus_pauses_budget() {
        let mut reset = El70xxErrorReset::default();
        let t0 = Instant::now();

        // While !bus_operational, error does NOT burn attempts or emit pulses.
        for ms in 0..300u64 {
            assert!(!reset.next_reset_bit_at(true, false, t0 + Duration::from_millis(ms)));
        }
        assert!(!reset.is_exhausted());

        // Flapping fault: error clears for 20 ms after each reset and immediately re-trips.
        let mut rising_edges = 0u32;
        let mut prev = false;
        let mut now = t0 + Duration::from_millis(300);
        for _ in 0..20 {
            for _ in 0..20 {
                let bit = reset.next_reset_bit_at(true, true, now);
                if bit && !prev {
                    rising_edges += 1;
                }
                prev = bit;
                now += Duration::from_millis(1);
            }
            for _ in 0..60 {
                let bit = reset.next_reset_bit_at(false, true, now);
                prev = bit;
                now += Duration::from_millis(1);
            }
        }
        assert_eq!(
            rising_edges,
            u32::from(El70xxErrorReset::MAX_AUTO_RESET_ATTEMPTS)
        );
        assert!(reset.is_exhausted());
    }

    #[test]
    fn manual_reset_rearms_exhausted_budget_under_continuous_error_without_consuming_auto_budget() {
        let mut reset = El70xxErrorReset::default();
        let t0 = Instant::now();

        // Exhaust all 3 attempts under continuous error = true.
        for ms in 0..300u64 {
            _ = reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(ms));
        }
        assert!(reset.is_exhausted());
        assert!(!reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(301)));

        // Hold manual reset for 200 ms with error STILL true (never passes error = false).
        reset.set_manual(true);
        assert!(reset.manual());
        for ms in 302..502u64 {
            assert!(reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(ms)));
        }
        // Release manual reset while error remains true: enforces 50 ms low gap, then re-armed auto pulse fires.
        reset.set_manual(false);
        assert!(!reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(503)));
        assert!(!reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(550)));
        assert!(reset.next_reset_bit_at(true, true, t0 + Duration::from_millis(552)));
    }

    #[test]
    fn all_el70xx_variants_map_raw_bit1_avoid_rmw_latch_and_resolve_is_bus_operational() {
        fn check_variant<D: StepperVelocityEL70x1Device>(
            dev: &mut D,
            set_err: impl Fn(&mut D, bool),
        ) {
            dev.set_output(
                0,
                StepperVelocityEL70x1Output {
                    velocity: 432,
                    enable: true,
                    reduce_torque: false,
                    reset: false,
                    set_counter: None,
                },
            )
            .expect("valid port 0");

            let mut buf = [0u8; 8];
            set_err(dev, true);
            dev.output_pre_process().expect("pulse cycle");
            dev.output(buf.view_bits_mut::<Lsb0>()).expect("raw output");
            assert_eq!(buf[4] & 0x03, 0x03);
            assert_eq!(i16::from_le_bytes([buf[6], buf[7]]), 432);

            // RMW setter during active auto-pulse must NOT latch manual_reset high.
            dev.set_enabled(0, true);
            assert!(!dev.get_output(0).unwrap().reset);
            set_err(dev, false);
            dev.output_pre_process().expect("clear cycle");
            dev.output(buf.view_bits_mut::<Lsb0>()).expect("raw output");
            assert_eq!(buf[4] & 0x03, 0x01);

            // Method syntax must compile without E0034 ambiguity on both concrete and &dyn,
            // and !bus_operational must suppress automatic reset pulses on the wire.
            dev.set_bus_operational(false);
            assert!(!dev.is_bus_operational());
            let dyn_dev: &dyn StepperVelocityEL70x1Device = dev;
            assert!(!dyn_dev.is_bus_operational());
            set_err(dev, true);
            dev.output_pre_process().expect("non-op cycle");
            dev.output(buf.view_bits_mut::<Lsb0>()).expect("raw output");
            assert_eq!(buf[4] & 0x03, 0x01);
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
        check_variant(&mut d0030, |d, e| {
            d.txpdo.stm_status.as_mut().unwrap().error = e;
        });

        let mut d7041 = EL7041_0052::new();
        d7041.configuration.stm_features.operation_mode =
            qitech_lib_ethercat_hal::shared_config::el70x1::EL70x1OperationMode::DirectVelocity;
        check_variant(&mut d7041, |d, e| {
            d.txpdo.stm_status.as_mut().unwrap().error = e;
        });

        let mut d7037 = EL7037::new();
        d7037.configuration.stm_features.operation_mode =
            qitech_lib_ethercat_hal::shared_config::el70x7::EL70x1OperationMode::DirectVelocity;
        check_variant(&mut d7037, |d, e| {
            d.txpdo.stm_status.as_mut().unwrap().error = e;
        });
    }
}
