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
    /// Maximum `WriteOp` attempts per subdevice within `window` (capped at [`MAX_TRACKED_ATTEMPTS`]).
    pub max_attempts: u32,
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
            max_inspect_retries: 60,
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: None,
        }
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
    attempts: [Option<Instant>; MAX_TRACKED_ATTEMPTS],
    next_attempt_slot: usize,
    inspect_failures: u32,
    dropped_at: Option<Instant>,
    last_status_code: Option<AlStatusCode>,
    pending_event: Option<RecoveryEvent>,
}

impl SlotState {
    const fn new() -> Self {
        Self {
            phase: SlotPhase::Idle,
            attempts: [None; MAX_TRACKED_ATTEMPTS],
            next_attempt_slot: 0,
            inspect_failures: 0,
            dropped_at: None,
            last_status_code: None,
            pending_event: None,
        }
    }

    fn record_attempt(&mut self, now: Instant) {
        self.attempts[self.next_attempt_slot] = Some(now);
        self.next_attempt_slot = (self.next_attempt_slot + 1) % MAX_TRACKED_ATTEMPTS;
    }

    fn attempts_in_window(&self, now: Instant, window: Duration) -> u32 {
        self.attempts
            .iter()
            .flatten()
            .filter(|&&ts| now.saturating_duration_since(ts) <= window)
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
                        slot.pending_event = Some(RecoveryEvent::Recovered {
                            index,
                            attempts_in_window: slot.attempts_in_window(now, self.config.window),
                            downtime,
                            last_status_code: slot.last_status_code,
                        });
                        slot.phase = SlotPhase::Idle;
                        slot.attempts = [None; MAX_TRACKED_ATTEMPTS];
                        slot.next_attempt_slot = 0;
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
        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.attempts_in_window(now, self.config.window) >= max_attempts {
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

        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        if slot.attempts_in_window(now, self.config.window) >= max_attempts {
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

            slot.record_attempt(now);
            let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
            if slot.attempts_in_window(now, self.config.window) >= max_attempts {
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
            slot.record_attempt(now);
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
            max_inspect_retries: 60,
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: Some(&[EL7031_ID, (0x2, 0x1b81_3052)]),
        })
    }

    #[test]
    fn default_config_matches_expected_limits() {
        let cfg = OpRecoveryConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.max_attempts, 5);
        assert_eq!(cfg.max_inspect_retries, 60);
        assert_eq!(cfg.stable_cycles_before_recovery, 50);
        assert_eq!(cfg.window, Duration::from_secs(60));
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
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t1),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        assert_eq!(
            tracker.next_action(t1),
            Some(RecoveryAction::WriteOp { index: 0 })
        );
        tracker.on_write_result(0, false, true, t1);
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
    fn clean_safeop_skips_code_and_ack_and_requests_op_directly() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t0),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::WriteOp { index: 0 })
        );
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
            let decision = tracker.on_inspect_code_result(0, Some(forbidden), t0);
            assert!(matches!(decision, InspectDecision::LockedOut { .. }));
            assert!(tracker.is_locked_out(0));
            assert_eq!(tracker.next_action(t0), None);
        }

        for bad_state in [0x0001u16, 0x0002u16] {
            let mut tracker = tracker_for_el70xx();
            let t0 = Instant::now();
            tracker.observe_states(&[SubDeviceState::PreOp], &[EL7031_ID], t0);
            let decision = tracker.on_inspect_status_result(0, Ok(bad_state), t0);
            assert!(matches!(decision, InspectDecision::LockedOut { .. }));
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

        let t1 = t0 + Duration::from_millis(100);
        tracker.observe_states(
            &[SubDeviceState::Op, SubDeviceState::SafeOp],
            &[EL2004_ID, EL7031_ID],
            t1,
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
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: Some(&[EL7031_ID]),
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        for i in 0..3u64 {
            let t = t0 + Duration::from_millis(i * 50);
            assert_eq!(
                tracker.on_inspect_status_result(0, Ok(0x0014), t),
                InspectDecision::NeedsCode {
                    raw_al_status: 0x0014,
                }
            );
            assert_eq!(
                tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t),
                InspectDecision::NeedsAck {
                    raw_al_status: 0x0014,
                    status_code: Some(AlStatusCode::SyncManagerWatchdog),
                }
            );
            tracker.on_write_result(0, true, false, t);
            assert!(!tracker.is_locked_out(0));
        }

        let t_ok = t0 + Duration::from_millis(200);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_ok),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        tracker.on_write_result(0, false, true, t_ok);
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
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t1),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        tracker.on_write_result(0, false, true, t1);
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
    fn circuit_breaker_locks_out_after_three_attempts_within_window_and_expires() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 10);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);
            assert_eq!(
                tracker.next_action(t),
                Some(RecoveryAction::InspectStatus { index: 0 })
            );
            assert_eq!(
                tracker.on_inspect_status_result(0, Ok(0x0014), t),
                InspectDecision::NeedsCode {
                    raw_al_status: 0x0014,
                }
            );
            assert_eq!(
                tracker.next_action(t),
                Some(RecoveryAction::InspectCode { index: 0 })
            );
            assert_eq!(
                tracker.on_inspect_code_result(0, Some(AlStatusCode::SynchronizationError), t),
                InspectDecision::NeedsAck {
                    raw_al_status: 0x0014,
                    status_code: Some(AlStatusCode::SynchronizationError),
                }
            );
            tracker.on_write_result(0, true, true, t);
            let t_op = t + Duration::from_millis(50);
            assert_eq!(
                tracker.next_action(t_op),
                Some(RecoveryAction::InspectStatus { index: 0 })
            );
            assert_eq!(
                tracker.on_inspect_status_result(0, Ok(0x0004), t_op),
                InspectDecision::NeedsOpRequest {
                    raw_al_status: 0x0004,
                }
            );
            tracker.on_write_result(0, false, true, t_op);
            // Subdevice stays in SafeOp past op_confirm_timeout -> next attempt without reaching Op.
            tracker.observe_states(
                &[SubDeviceState::SafeOp],
                &[EL7031_ID],
                t_op + Duration::from_millis(1000),
            );
        }

        let t_trip = t0 + Duration::from_secs(30);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_trip);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t_trip),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        let locked =
            tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t_trip);
        assert!(matches!(locked, InspectDecision::LockedOut { .. }));
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.next_action(t_trip), None);

        // After window (60s) expires from t_trip, BudgetLockedOut automatically cools down without needing Op.
        let t_later = t_trip + Duration::from_secs(61);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_later);
        assert!(!tracker.is_locked_out(0));
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t_later),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t_later),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
            }
        );
    }

    #[test]
    fn inspect_read_failures_do_not_exhaust_write_op_budget() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        for i in 1..=5u32 {
            let t = t0 + Duration::from_millis(u64::from(i) * 50);
            assert_eq!(
                tracker.next_action(t),
                Some(RecoveryAction::InspectStatus { index: 0 })
            );
            assert_eq!(
                tracker.on_inspect_status_result(0, Err(()), t),
                InspectDecision::RetryReadFailure {
                    inspect_failures: i
                }
            );
            assert!(!tracker.is_locked_out(0));
        }

        let t_code = t0 + Duration::from_millis(300);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t_code),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, None, t_code),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1
            }
        );

        let t_ok = t_code + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t_ok),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Some(AlStatusCode::SyncManagerWatchdog), t_ok),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
            }
        );
        tracker.on_write_result(0, true, true, t_ok);

        let t_op = t_ok + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_op),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        tracker.on_write_result(0, false, true, t_op);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t_op);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                attempts_in_window: 1,
                downtime: Duration::from_millis(400),
                last_status_code: Some(AlStatusCode::SyncManagerWatchdog),
            })
        );
    }

    #[test]
    fn inspect_read_failures_lock_out_at_max_inspect_retries() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 3,
            max_inspect_retries: 3,
            window: Duration::from_secs(60),
            step_interval: Duration::from_millis(50),
            op_confirm_timeout: Duration::from_millis(1000),
            stable_cycles_before_recovery: 50,
            allowed_identities: Some(&[EL7031_ID]),
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        assert_eq!(
            tracker.on_inspect_status_result(0, Err(()), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1
            }
        );
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(()), t0 + Duration::from_millis(50)),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2
            }
        );
        let locked = tracker.on_inspect_status_result(0, Err(()), t0 + Duration::from_millis(100));
        assert!(matches!(locked, InspectDecision::LockedOut { .. }));
        assert!(tracker.is_locked_out(0));
    }

    #[test]
    fn round_robin_emits_at_most_one_action_per_call() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL7031_ID, EL7031_ID],
            t0,
        );

        let a1 = tracker.next_action(t0);
        assert_eq!(a1, Some(RecoveryAction::InspectStatus { index: 0 }));
        let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t0);

        let a2 = tracker.next_action(t0);
        assert_eq!(a2, Some(RecoveryAction::InspectStatus { index: 1 }));
    }

    #[test]
    fn has_non_idle_slots_includes_locked_out_and_op_clears_it() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);
            let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t);
            tracker.on_write_result(0, false, true, t);
        }

        let t_lock = t0 + Duration::from_secs(6);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_lock);
        let decision = tracker.on_inspect_status_result(0, Ok(0x0004), t_lock);
        assert!(matches!(decision, InspectDecision::LockedOut { .. }));
        assert!(tracker.is_locked_out(0));
        assert!(!tracker.has_active_work());
        assert!(tracker.has_non_idle_slots());

        let t_op = t0 + Duration::from_secs(7);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t_op);
        assert!(!tracker.is_locked_out(0));
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered { index: 0, .. })
        ));
        assert!(!tracker.has_non_idle_slots());

        let t_next = t0 + Duration::from_secs(8);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_next);
        assert_eq!(
            tracker.next_action(t_next),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
    }

    #[test]
    fn recovered_clears_attempt_budget_for_subsequent_dropout() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        // First dropout burns all 3 attempts before recovering to Op.
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);
            let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t);
            tracker.on_write_result(0, false, true, t);
        }
        let t_rec = t0 + Duration::from_secs(5);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t_rec);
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
        let decision = tracker.on_inspect_status_result(0, Ok(0x0004), t2);
        assert!(matches!(decision, InspectDecision::NeedsOpRequest { .. }));
        assert!(!tracker.is_locked_out(0));
    }

    #[test]
    fn budget_lockout_exits_after_window_while_fatal_al_lockout_stays_permanent() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        // Slot 0: exhaust circuit-breaker budget without reaching Op.
        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL7031_ID, EL7031_ID],
            t0,
        );
        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(
                &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
                &[EL7031_ID, EL7031_ID],
                t,
            );
            let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t);
            tracker.on_write_result(0, false, true, t);
        }
        let t_lock = t0 + Duration::from_secs(6);
        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL7031_ID, EL7031_ID],
            t_lock,
        );
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_lock),
            InspectDecision::LockedOut { .. }
        ));

        // Slot 1: non-recoverable fatal AL status code locks out permanently.
        let _ = tracker.on_inspect_status_result(1, Ok(0x0014), t_lock);
        assert!(matches!(
            tracker.on_inspect_code_result(1, Some(AlStatusCode::FatalSyncError), t_lock),
            InspectDecision::LockedOut { .. }
        ));

        // Before window expires, both remain locked out.
        let t_mid = t_lock + Duration::from_secs(30);
        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL7031_ID, EL7031_ID],
            t_mid,
        );
        assert!(tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));

        // After 60s window expires, slot 0 cools down and re-enters InspectStatus; slot 1 stays locked out.
        let t_cool = t_lock + Duration::from_secs(61);
        tracker.observe_states(
            &[SubDeviceState::SafeOp, SubDeviceState::SafeOp],
            &[EL7031_ID, EL7031_ID],
            t_cool,
        );
        assert!(!tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));
        assert_eq!(
            tracker.next_action(t_cool),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
    }
}
