use std::time::{Duration, Instant};

use ethercrab::{AlStatusCode, SubDeviceState};

use crate::MAX_SUBDEVICES;
pub use crate::al_diagnostics::{AL_STATUS_ERROR_FLAG, AL_STATUS_STATE_MASK, decode_al_status};

/// ETG1000.4 Table 35 AL Control request for SafeOp with error acknowledgement (`0x0014`).
pub const AL_CONTROL_SAFEOP_ACK: u16 = 0x0014;
/// ETG1000.4 Table 35 AL Control request for Op (`0x0008`).
pub const AL_CONTROL_OP: u16 = 0x0008;

/// Maximum number of `WriteOp` attempt timestamps tracked per subdevice in the rolling window.
/// `OpRecoveryConfig::max_attempts` is capped at this value.
pub const MAX_TRACKED_ATTEMPTS: usize = 16;

/// Policy for recovering individual subdevices that leave `OP` during cyclic exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpRecoveryConfig {
    pub enabled: bool,
    /// Maximum `WriteOp` attempts per single outage episode (capped at [`MAX_TRACKED_ATTEMPTS`]).
    pub max_attempts: u32,
    /// Maximum completed outage recoveries per subdevice within `window` before the flapping
    /// circuit-breaker locks out (capped at [`MAX_TRACKED_ATTEMPTS`]).
    pub max_recoveries_in_window: u32,
    /// Maximum consecutive `Inspect` / `WriteAck` failures before locking out a subdevice,
    /// tracked separately from `WriteOp` attempts.
    pub max_inspect_retries: u32,
    pub window: Duration,
    pub step_interval: Duration,
    pub op_confirm_timeout: Duration,
    /// Number of consecutive error-free cyclic `tx_rx_dc` exchanges required before sending
    /// `FPRD`/`FPWR` recovery frames.
    pub stable_cycles_before_recovery: u32,
    /// Optional `(vendor_id, product_id)` allowlist. `None` allows any subdevice.
    pub allowed_identities: Option<&'static [(u32, u32)]>,
}

impl Default for OpRecoveryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_attempts: 5,
            max_recoveries_in_window: 5,
            max_inspect_retries: 60,
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: None,
        }
    }
}

impl OpRecoveryConfig {
    /// Worst-case wall-clock budget for a single outage recovery episode:
    /// stable-cycle debounce + `max_attempts` rounds of ack/confirm + 1 s safety margin.
    pub fn recovery_budget(&self, cycle_time: Duration) -> Duration {
        let attempts = self.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        let debounce = cycle_time.saturating_mul(self.stable_cycles_before_recovery);
        let per_attempt = self.step_interval.saturating_add(self.op_confirm_timeout);
        debounce
            .saturating_add(per_attempt.saturating_mul(attempts))
            .saturating_add(Duration::from_secs(1))
    }
}

/// Returns `true` if `config.allowed_identities` permits recovering `(vendor_id, product_id)`.
pub fn is_identity_allowed(config: &OpRecoveryConfig, vendor_id: u32, product_id: u32) -> bool {
    match config.allowed_identities {
        Some(allowed) => allowed
            .iter()
            .any(|&(vendor, product)| vendor == vendor_id && product == product_id),
        None => true,
    }
}

/// Allowlist of transient bus/sync AL status codes eligible for automatic `SAFE-OP -> OP` recovery.
pub fn is_recoverable_al_status_code(code: AlStatusCode) -> bool {
    matches!(
        code,
        AlStatusCode::NoError
            | AlStatusCode::NoValidInputsAvailable
            | AlStatusCode::NoValidOutputs
            | AlStatusCode::SynchronizationError
            | AlStatusCode::SyncManagerWatchdog
            | AlStatusCode::NoValidInputsAndOutputs
            | AlStatusCode::PllError
            | AlStatusCode::DcSyncIoError
            | AlStatusCode::DcSyncTimeoutError
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    InspectStatus { index: usize },
    InspectCode { index: usize },
    WriteAck { index: usize },
    WriteOp { index: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectDecision {
    NeedsCode {
        raw_al_status: u16,
    },
    NeedsAck {
        raw_al_status: u16,
        status_code: Option<AlStatusCode>,
    },
    NeedsOpRequest {
        raw_al_status: u16,
    },
    LockedOut {
        state: Option<SubDeviceState>,
        error_flag: bool,
        status_code: Option<AlStatusCode>,
        reason: &'static str,
    },
    RetryReadFailure {
        inspect_failures: u32,
    },
    RetryLater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryEvent {
    Recovered {
        index: usize,
        attempts_in_window: u32,
        downtime: Duration,
        last_status_code: Option<AlStatusCode>,
    },
    NonTargetLockedOut {
        index: usize,
        state: SubDeviceState,
        vendor_id: u32,
        product_id: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotPhase {
    Idle,
    NeedInspectStatus {
        earliest: Instant,
    },
    NeedInspectCode {
        earliest: Instant,
        raw_al_status: u16,
    },
    NeedAck {
        earliest: Instant,
    },
    NeedOpRequest {
        earliest: Instant,
    },
    WaitingForOp {
        requested_at: Instant,
    },
    BudgetLockedOut {
        until: Instant,
    },
    LockedOut,
    NonTargetLockedOut,
}

#[derive(Clone, Copy, Debug)]
struct SlotState {
    phase: SlotPhase,
    outage_attempts: u32,
    recoveries: [Option<Instant>; MAX_TRACKED_ATTEMPTS],
    next_recovery_slot: usize,
    inspect_failures: u32,
    dropped_at: Option<Instant>,
    last_status_code: Option<AlStatusCode>,
    pending_event: Option<RecoveryEvent>,
}

impl SlotState {
    const fn new() -> Self {
        Self {
            phase: SlotPhase::Idle,
            outage_attempts: 0,
            recoveries: [None; MAX_TRACKED_ATTEMPTS],
            next_recovery_slot: 0,
            inspect_failures: 0,
            dropped_at: None,
            last_status_code: None,
            pending_event: None,
        }
    }

    fn record_recovery(&mut self, now: Instant) {
        self.recoveries[self.next_recovery_slot] = Some(now);
        self.next_recovery_slot = (self.next_recovery_slot + 1) % MAX_TRACKED_ATTEMPTS;
    }

    fn recoveries_in_window(&self, now: Instant, window: Duration) -> u32 {
        self.recoveries
            .iter()
            .flatten()
            .filter(|&&ts| now.saturating_duration_since(ts) < window)
            .count() as u32
    }
}

/// Fixed-capacity per-subdevice state machine coordinating bounded `SAFE-OP -> OP` recovery.
pub struct OpRecoveryTracker {
    config: OpRecoveryConfig,
    slots: [SlotState; MAX_SUBDEVICES],
    next_poll_index: usize,
}

impl OpRecoveryTracker {
    pub const fn new(config: OpRecoveryConfig) -> Self {
        Self {
            config,
            slots: [SlotState::new(); MAX_SUBDEVICES],
            next_poll_index: 0,
        }
    }

    /// Returns `true` when at least one slot is actively recovering or awaiting confirmation.
    pub fn has_active_work(&self) -> bool {
        self.slots.iter().any(|slot| {
            slot.pending_event.is_some()
                || !matches!(
                    slot.phase,
                    SlotPhase::Idle
                        | SlotPhase::BudgetLockedOut { .. }
                        | SlotPhase::LockedOut
                        | SlotPhase::NonTargetLockedOut
                )
        })
    }

    /// Returns `true` when any slot is not `Idle` (including locked-out slots) or holds a pending event.
    pub fn has_non_idle_slots(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.pending_event.is_some() || !matches!(slot.phase, SlotPhase::Idle))
    }

    pub fn is_locked_out(&self, index: usize) -> bool {
        self.slots.get(index).is_some_and(|slot| {
            matches!(
                slot.phase,
                SlotPhase::BudgetLockedOut { .. }
                    | SlotPhase::LockedOut
                    | SlotPhase::NonTargetLockedOut
            )
        })
    }

    /// Updates slot states from cyclic `TxRxResponse::subdevice_states` with zero heap allocations.
    pub fn observe_states(
        &mut self,
        states: &[SubDeviceState],
        identities: &[(u32, u32)],
        now: Instant,
    ) {
        let count = states.len().min(identities.len()).min(MAX_SUBDEVICES);
        for index in 0..count {
            let state = states[index];
            let slot = &mut self.slots[index];

            if state == SubDeviceState::Op {
                match slot.phase {
                    SlotPhase::Idle => {}
                    SlotPhase::NonTargetLockedOut => {
                        slot.phase = SlotPhase::Idle;
                        slot.inspect_failures = 0;
                        slot.dropped_at = None;
                        slot.last_status_code = None;
                    }
                    _ => {
                        let downtime = slot
                            .dropped_at
                            .map(|t| now.saturating_duration_since(t))
                            .unwrap_or(Duration::ZERO);
                        let attempts = slot.outage_attempts;
                        if attempts > 0 {
                            slot.record_recovery(now);
                        }
                        slot.pending_event = Some(RecoveryEvent::Recovered {
                            index,
                            attempts_in_window: attempts,
                            downtime,
                            last_status_code: slot.last_status_code,
                        });
                        slot.phase = SlotPhase::Idle;
                        slot.outage_attempts = 0;
                        slot.inspect_failures = 0;
                        slot.dropped_at = None;
                        slot.last_status_code = None;
                    }
                }
                continue;
            }

            if !self.config.enabled {
                continue;
            }

            match slot.phase {
                SlotPhase::Idle => {
                    let (vendor_id, product_id) = identities[index];
                    if !is_identity_allowed(&self.config, vendor_id, product_id) {
                        slot.phase = SlotPhase::NonTargetLockedOut;
                        slot.pending_event = Some(RecoveryEvent::NonTargetLockedOut {
                            index,
                            state,
                            vendor_id,
                            product_id,
                        });
                        continue;
                    }
                    slot.dropped_at = Some(now);
                    slot.inspect_failures = 0;
                    slot.last_status_code = None;
                    slot.phase = SlotPhase::NeedInspectStatus { earliest: now };
                }
                SlotPhase::WaitingForOp { requested_at }
                    if now.saturating_duration_since(requested_at)
                        >= self.config.op_confirm_timeout =>
                {
                    slot.phase = SlotPhase::NeedInspectStatus { earliest: now };
                }
                SlotPhase::BudgetLockedOut { until } if now >= until => {
                    slot.outage_attempts = 0;
                    slot.inspect_failures = 0;
                    slot.phase = SlotPhase::NeedInspectStatus { earliest: now };
                }
                _ => {}
            }
        }
    }

    pub fn take_event(&mut self) -> Option<RecoveryEvent> {
        for slot in &mut self.slots {
            if let Some(event) = slot.pending_event.take() {
                return Some(event);
            }
        }
        None
    }

    /// Selects at most one ready register operation across all subdevices in round-robin order.
    pub fn next_action(&mut self, now: Instant) -> Option<RecoveryAction> {
        if !self.config.enabled {
            return None;
        }

        for offset in 0..MAX_SUBDEVICES {
            let index = (self.next_poll_index + offset) % MAX_SUBDEVICES;
            let action = match self.slots[index].phase {
                SlotPhase::NeedInspectStatus { earliest } if now >= earliest => {
                    Some(RecoveryAction::InspectStatus { index })
                }
                SlotPhase::NeedInspectCode { earliest, .. } if now >= earliest => {
                    Some(RecoveryAction::InspectCode { index })
                }
                SlotPhase::NeedAck { earliest } if now >= earliest => {
                    Some(RecoveryAction::WriteAck { index })
                }
                SlotPhase::NeedOpRequest { earliest } if now >= earliest => {
                    Some(RecoveryAction::WriteOp { index })
                }
                _ => None,
            };

            if action.is_some() {
                self.next_poll_index = (index + 1) % MAX_SUBDEVICES;
                return action;
            }
        }

        None
    }

    pub fn on_inspect_status_result(
        &mut self,
        index: usize,
        al_status: Result<u16, ()>,
        now: Instant,
    ) -> InspectDecision {
        let Some(slot) = self.slots.get_mut(index) else {
            return InspectDecision::RetryLater;
        };

        let Ok(raw_status) = al_status else {
            slot.inspect_failures = slot.inspect_failures.saturating_add(1);
            if slot.inspect_failures >= self.config.max_inspect_retries {
                slot.phase = SlotPhase::LockedOut;
                return InspectDecision::LockedOut {
                    state: None,
                    error_flag: false,
                    status_code: None,
                    reason: "inspect register read retry limit exhausted",
                };
            }
            slot.phase = SlotPhase::NeedInspectStatus {
                earliest: now + self.config.step_interval,
            };
            return InspectDecision::RetryReadFailure {
                inspect_failures: slot.inspect_failures,
            };
        };

        let (state, error_flag) = decode_al_status(raw_status);
        if state == Some(SubDeviceState::Op) && !error_flag {
            slot.inspect_failures = 0;
            slot.dropped_at = None;
            slot.last_status_code = None;
            slot.phase = SlotPhase::Idle;
            return InspectDecision::RetryLater;
        }

        if state != Some(SubDeviceState::SafeOp) {
            slot.inspect_failures = 0;
            slot.phase = SlotPhase::LockedOut;
            return InspectDecision::LockedOut {
                state,
                error_flag,
                status_code: None,
                reason: "subdevice is not in SafeOp",
            };
        }

        if error_flag {
            slot.inspect_failures = 0;
            slot.phase = SlotPhase::NeedInspectCode {
                earliest: now,
                raw_al_status: raw_status,
            };
            return InspectDecision::NeedsCode {
                raw_al_status: raw_status,
            };
        }

        slot.inspect_failures = 0;
        let max_recoveries = self
            .config
            .max_recoveries_in_window
            .min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.recoveries_in_window(now, self.config.window) >= max_recoveries {
            slot.phase = SlotPhase::BudgetLockedOut {
                until: now + self.config.window,
            };
            return InspectDecision::LockedOut {
                state,
                error_flag: false,
                status_code: slot.last_status_code,
                reason: "recovery flapping circuit-breaker budget exhausted",
            };
        }
        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.outage_attempts >= max_attempts {
            slot.phase = SlotPhase::BudgetLockedOut {
                until: now + self.config.window,
            };
            return InspectDecision::LockedOut {
                state,
                error_flag: false,
                status_code: slot.last_status_code,
                reason: "recovery circuit-breaker budget exhausted",
            };
        }

        slot.phase = SlotPhase::NeedOpRequest { earliest: now };
        InspectDecision::NeedsOpRequest {
            raw_al_status: raw_status,
        }
    }

    pub fn on_inspect_code_result(
        &mut self,
        index: usize,
        al_status_code: Option<AlStatusCode>,
        now: Instant,
    ) -> InspectDecision {
        let Some(slot) = self.slots.get_mut(index) else {
            return InspectDecision::RetryLater;
        };

        let SlotPhase::NeedInspectCode { raw_al_status, .. } = slot.phase else {
            return InspectDecision::RetryLater;
        };

        let Some(code) = al_status_code else {
            slot.inspect_failures = slot.inspect_failures.saturating_add(1);
            if slot.inspect_failures >= self.config.max_inspect_retries {
                slot.phase = SlotPhase::LockedOut;
                return InspectDecision::LockedOut {
                    state: Some(SubDeviceState::SafeOp),
                    error_flag: true,
                    status_code: None,
                    reason: "failed to read AL status code while ERR flag was set",
                };
            }
            slot.phase = SlotPhase::NeedInspectStatus {
                earliest: now + self.config.step_interval,
            };
            return InspectDecision::RetryReadFailure {
                inspect_failures: slot.inspect_failures,
            };
        };

        slot.inspect_failures = 0;
        slot.last_status_code = Some(code);
        if !is_recoverable_al_status_code(code) {
            slot.phase = SlotPhase::LockedOut;
            return InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(code),
                reason: "AL status code is not in recoverable communication allowlist",
            };
        }

        let max_recoveries = self
            .config
            .max_recoveries_in_window
            .min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.recoveries_in_window(now, self.config.window) >= max_recoveries {
            slot.phase = SlotPhase::BudgetLockedOut {
                until: now + self.config.window,
            };
            return InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(code),
                reason: "recovery flapping circuit-breaker budget exhausted",
            };
        }

        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.outage_attempts >= max_attempts {
            slot.phase = SlotPhase::BudgetLockedOut {
                until: now + self.config.window,
            };
            return InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(code),
                reason: "recovery circuit-breaker budget exhausted",
            };
        }

        slot.phase = SlotPhase::NeedAck { earliest: now };
        InspectDecision::NeedsAck {
            raw_al_status,
            status_code: Some(code),
        }
    }

    pub fn on_write_result(&mut self, index: usize, is_ack: bool, ok: bool, now: Instant) {
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };

        if !ok {
            if is_ack {
                slot.inspect_failures = slot.inspect_failures.saturating_add(1);
                if slot.inspect_failures >= self.config.max_inspect_retries {
                    slot.phase = SlotPhase::LockedOut;
                } else {
                    slot.phase = SlotPhase::NeedInspectStatus {
                        earliest: now + self.config.step_interval,
                    };
                }
                return;
            }

            slot.outage_attempts = slot.outage_attempts.saturating_add(1);
            let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
            if slot.outage_attempts >= max_attempts {
                slot.phase = SlotPhase::BudgetLockedOut {
                    until: now + self.config.window,
                };
            } else {
                slot.phase = SlotPhase::NeedInspectStatus {
                    earliest: now + self.config.step_interval,
                };
            }
            return;
        }

        if is_ack {
            slot.inspect_failures = 0;
            slot.phase = SlotPhase::NeedInspectStatus {
                earliest: now + self.config.step_interval,
            };
        } else {
            slot.outage_attempts = slot.outage_attempts.saturating_add(1);
            slot.phase = SlotPhase::WaitingForOp { requested_at: now };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EL7031_ID: (u32, u32) = (0x2, 0x1b77_3052);
    const EL2004_ID: (u32, u32) = (0x2, 0x07d4_3052);

    fn tracker_for_el70xx() -> OpRecoveryTracker {
        OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 3,
            max_recoveries_in_window: 3,
            max_inspect_retries: 60,
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: Some(&[EL7031_ID, (0x2, 0x1b81_3052)]),
        })
    }

    fn drive_clean_safeop_write_op(
        tracker: &mut OpRecoveryTracker,
        index: usize,
        t: Instant,
        write_ok: bool,
    ) {
        let decision = tracker.on_inspect_status_result(index, Ok(0x0004), t);
        assert_eq!(
            decision,
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        tracker.on_write_result(index, false, write_ok, t);
    }

    #[test]
    fn happy_path_safeop_err_inspect_code_ack_then_op() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t0),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectCode { index: 0 })
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t0),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
            }
        );
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::WriteAck { index: 0 })
        );

        tracker.on_write_result(0, true, true, t0);
        assert_eq!(tracker.next_action(t0 + Duration::from_millis(49)), None);

        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            tracker.next_action(t1),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        drive_clean_safeop_write_op(&mut tracker, 0, t1, true);
        assert_eq!(tracker.next_action(t1), None);

        let t2 = t1 + Duration::from_millis(20);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t2);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                attempts_in_window: 1,
                downtime: Duration::from_millis(70),
                last_status_code: Some(AlStatusCode::SyncManagerWatchdog),
            })
        );
        assert!(!tracker.has_active_work());
    }

    #[test]
    fn non_allowlisted_status_code_and_non_safeop_lock_out() {
        for forbidden in [
            AlStatusCode::FatalSyncError,
            AlStatusCode::InvalidOutputConfiguration,
            AlStatusCode::SubDeviceNeedsColdStart,
            AlStatusCode::Unknown(0x9999),
        ] {
            let mut tracker = tracker_for_el70xx();
            let t0 = Instant::now();
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
            assert_eq!(
                tracker.on_inspect_status_result(0, Ok(0x0014), t0),
                InspectDecision::NeedsCode {
                    raw_al_status: 0x0014,
                }
            );
            assert!(matches!(
                tracker.on_inspect_code_result(0, Some(forbidden), t0),
                InspectDecision::LockedOut { .. }
            ));
            assert!(tracker.is_locked_out(0));
            assert_eq!(tracker.next_action(t0), None);
        }

        for bad_state in [0x0001u16, 0x0002u16] {
            let mut tracker = tracker_for_el70xx();
            let t0 = Instant::now();
            tracker.observe_states(&[SubDeviceState::PreOp], &[EL7031_ID], t0);
            assert!(matches!(
                tracker.on_inspect_status_result(0, Ok(bad_state), t0),
                InspectDecision::LockedOut { .. }
            ));
            assert!(tracker.is_locked_out(0));
            assert_eq!(tracker.next_action(t0), None);
        }
    }

    #[test]
    fn non_target_identity_locks_out_and_does_not_emit_recovered_on_op() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL2004_ID, EL7031_ID],
            t0,
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::NonTargetLockedOut {
                index: 0,
                state: SubDeviceState::SafeOp,
                vendor_id: EL2004_ID.0,
                product_id: EL2004_ID.1,
            })
        );
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 1 })
        );

        tracker.observe_states(
            &[SubDeviceState::Op, SubDeviceState::SafeOp],
            &[EL2004_ID, EL7031_ID],
            t0 + Duration::from_millis(100),
        );
        assert!(!tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);
    }

    #[test]
    fn failed_write_ack_does_not_consume_write_op_budget() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_inspect_retries: 5,
            allowed_identities: Some(&[EL7031_ID]),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        for i in 0..3u64 {
            let t = t0 + Duration::from_millis(i * 50);
            let _ = tracker.on_inspect_status_result(0, Ok(0x0014), t);
            let _ = tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t);
            tracker.on_write_result(0, true, false, t);
            assert!(!tracker.is_locked_out(0));
        }

        let t_ok = t0 + Duration::from_millis(200);
        drive_clean_safeop_write_op(&mut tracker, 0, t_ok, true);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t_ok);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                attempts_in_window: 1,
                downtime: Duration::from_millis(200),
                last_status_code: Some(AlStatusCode::SyncManagerWatchdog),
            })
        );
    }

    #[test]
    fn failed_write_op_consumes_budget_and_locks_out() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 2,
            max_inspect_retries: 10,
            allowed_identities: Some(&[EL7031_ID]),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        drive_clean_safeop_write_op(&mut tracker, 0, t0, false);
        assert!(!tracker.is_locked_out(0));

        let t1 = t0 + Duration::from_millis(50);
        drive_clean_safeop_write_op(&mut tracker, 0, t1, false);
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.next_action(t1 + Duration::from_millis(50)), None);
    }

    #[test]
    fn inspect_status_already_op_clears_dropped_at() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0008), t0),
            InspectDecision::RetryLater
        );
        assert!(!tracker.has_non_idle_slots());

        let t1 = t0 + Duration::from_secs(10);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t1);
        drive_clean_safeop_write_op(&mut tracker, 0, t1, true);
        let t2 = t1 + Duration::from_millis(25);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t2);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                attempts_in_window: 1,
                downtime: Duration::from_millis(25),
                last_status_code: None,
            })
        );
    }

    #[test]
    fn inspect_read_failures_preserve_op_budget_and_lock_out_at_limit() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_inspect_retries: 3,
            allowed_identities: Some(&[EL7031_ID]),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        // Two read failures + a code-read failure still allow a successful WriteOp within max_attempts=1.
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(()), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1
            }
        );
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(()), t1),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2
            }
        );
        let t2 = t0 + Duration::from_millis(100);
        let _ = tracker.on_inspect_status_result(0, Ok(0x0014), t2);
        assert_eq!(
            tracker.on_inspect_code_result(0, None, t2),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1
            }
        );
        assert!(!tracker.is_locked_out(0));

        // Hitting max_inspect_retries (3) in a row locks out.
        let t3 = t0 + Duration::from_millis(150);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(()), t3),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2
            }
        );
        let t4 = t0 + Duration::from_millis(200);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Err(()), t4),
            InspectDecision::LockedOut { .. }
        ));
        assert!(tracker.is_locked_out(0));
    }

    #[test]
    fn recovered_clears_attempt_budget_for_subsequent_dropout() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        // First dropout burns all 3 attempts before recovering to Op.
        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);
            drive_clean_safeop_write_op(&mut tracker, 0, t, true);
        }
        tracker.observe_states(
            &[SubDeviceState::Op],
            &[EL7031_ID],
            t0 + Duration::from_secs(5),
        );
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                attempts_in_window: 3,
                ..
            })
        ));

        // Second dropout 2s later still has a fresh 3-attempt budget.
        let t2 = t0 + Duration::from_secs(7);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t2);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t2),
            InspectDecision::NeedsOpRequest { .. }
        ));
        assert!(!tracker.is_locked_out(0));
    }

    #[test]
    fn budget_lockout_cools_down_while_fatal_al_stays_permanent_and_op_clears_slot() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();
        let two_safeop = [SubDeviceState::SafeOp, SubDeviceState::SafeOp];
        let two_ids = [EL7031_ID, EL7031_ID];

        tracker.observe_states(&two_safeop, &two_ids, t0);
        // Round-robin alternates between ready slots.
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 1 })
        );

        // Slot 0 exhausts all 3 attempts -> BudgetLockedOut; slot 1 hits fatal AL -> permanent LockedOut.
        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&two_safeop, &two_ids, t);
            drive_clean_safeop_write_op(&mut tracker, 0, t, true);
        }
        let t_lock = t0 + Duration::from_secs(6);
        tracker.observe_states(&two_safeop, &two_ids, t_lock);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_lock),
            InspectDecision::LockedOut { .. }
        ));
        let _ = tracker.on_inspect_status_result(1, Ok(0x0014), t_lock);
        assert!(matches!(
            tracker.on_inspect_code_result(1, Some(AlStatusCode::FatalSyncError), t_lock),
            InspectDecision::LockedOut { .. }
        ));
        assert!(!tracker.has_active_work());
        assert!(tracker.has_non_idle_slots());

        // Mid-window: both stay locked out.
        tracker.observe_states(&two_safeop, &two_ids, t_lock + Duration::from_secs(30));
        assert!(tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));

        // Past 60s window: slot 0 cools down and re-enters InspectStatus; slot 1 stays permanently locked out.
        let t_cool = t_lock + Duration::from_secs(61);
        tracker.observe_states(&two_safeop, &two_ids, t_cool);
        assert!(!tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));
        assert_eq!(
            tracker.next_action(t_cool),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );

        // Reaching OP emits Recovered events and clears both slots to Idle.
        tracker.observe_states(
            &[SubDeviceState::Op, SubDeviceState::Op],
            &two_ids,
            t_cool + Duration::from_secs(1),
        );
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered { index: 0, .. })
        ));
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered { index: 1, .. })
        ));
        assert!(!tracker.has_non_idle_slots());
    }

    #[test]
    fn flapping_terminal_locks_out_after_max_recoveries_in_window() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        // 3 rapid 1-attempt drop/recover cycles consume max_recoveries_in_window (3).
        for i in 0..3u64 {
            let t_drop = t0 + Duration::from_secs(i * 5);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_drop);
            drive_clean_safeop_write_op(&mut tracker, 0, t_drop, true);
            tracker.observe_states(
                &[SubDeviceState::Op],
                &[EL7031_ID],
                t_drop + Duration::from_millis(20),
            );
            assert!(matches!(
                tracker.take_event(),
                Some(RecoveryEvent::Recovered {
                    attempts_in_window: 1,
                    ..
                })
            ));
        }

        // 4th dropout within the 60s window trips the flapping circuit breaker.
        let t_flap = t0 + Duration::from_secs(15);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_flap);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_flap),
            InspectDecision::LockedOut {
                reason: "recovery flapping circuit-breaker budget exhausted",
                ..
            }
        ));
        assert!(tracker.is_locked_out(0));

        // Stays locked mid-window, then cools down after window elapses.
        tracker.observe_states(
            &[SubDeviceState::SafeOp],
            &[EL7031_ID],
            t_flap + Duration::from_secs(30),
        );
        assert!(tracker.is_locked_out(0));

        let t_cool = t_flap + Duration::from_secs(60);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_cool);
        assert!(!tracker.is_locked_out(0));
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_cool),
            InspectDecision::NeedsOpRequest { .. }
        ));
    }

    #[test]
    fn recovery_budget_scales_with_config_parameters() {
        let base = OpRecoveryConfig::default();
        let base_budget = base.recovery_budget(Duration::from_millis(1));
        assert_eq!(base_budget, Duration::from_millis(6300));

        let slower = OpRecoveryConfig {
            max_attempts: 8,
            op_confirm_timeout: Duration::from_millis(1500),
            ..base
        };
        assert_eq!(
            slower.recovery_budget(Duration::from_millis(2)),
            Duration::from_millis(13500)
        );
    }
}
