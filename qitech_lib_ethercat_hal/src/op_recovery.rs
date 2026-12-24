use std::fmt;
use std::time::Duration;
use std::time::Instant;

use ethercrab::AlStatusCode;
use ethercrab::SubDeviceState;

use crate::MAX_SUBDEVICES;
pub(crate) use crate::al_diagnostics::decode_al_status;

/// ETG1000.4 Table 35 AL Control request for SafeOp with error acknowledgement (`0x0014`).
pub(crate) const AL_CONTROL_SAFEOP_ACK: u16 = 0x0014;
/// ETG1000.4 Table 35 AL Control request for Op (`0x0008`).
pub(crate) const AL_CONTROL_OP: u16 = 0x0008;

/// Maximum number of completed recovery timestamps tracked per subdevice in the rolling window.
/// `OpRecoveryConfig::max_attempts` and `max_recoveries_in_window` are clamped to `1..=16`.
const MAX_TRACKED_ATTEMPTS: usize = 16;

const MIN_BUDGET_COOLDOWN: Duration = Duration::from_millis(1);

/// Policy for recovering individual subdevices that leave `OP` during cyclic exchange.
///
/// When `enabled` is `true`, the OP loop performs at most one synchronous `FPRD`/`FPWR`
/// register exchange per cycle (in the idle window after publishing inputs) to inspect
/// `AlStatus`/`AlStatusCode`, acknowledge allowlisted transient errors, and request `OP`.
/// Note that a lost recovery PDU blocks for up to `(PDU_RETRY_COUNT + 1) * pdu_timeout`, and
/// recovering a subdevice re-enables its RxPDO outputs from the current PDI; permanent lockouts
/// (non-SafeOp states, unrecoverable AL codes, flapping, or repeated attempt exhaustion) abort
/// the OP loop with `EthercatErr::SubdeviceLockedOut`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpRecoveryConfig {
    /// Enables automatic `SafeOp -> OP` recovery and `SubdeviceLockedOut` abort in OP.
    /// Defaults to `false` (passive `all_op`/`subdevice_op_mask` tracking only).
    pub enabled: bool,
    /// Maximum `WriteOp` attempts per outage episode before cooldown/lockout (clamped to `1..=16`).
    pub max_attempts: u32,
    /// Maximum completed recoveries per subdevice within `window` before permanent flapping
    /// lockout (clamped to `1..=16`).
    pub max_recoveries_in_window: u32,
    /// Maximum consecutive `Inspect` / `WriteAck` failures before permanent lockout (clamped to `>= 1`).
    pub max_inspect_retries: u32,
    /// Rolling window for flapping detection and cooldown duration after the first attempt
    /// budget exhaustion (clamped to `>= 1 ms`).
    pub window: Duration,
    /// Minimum spacing between retry steps for the same subdevice.
    pub step_interval: Duration,
    /// Time to wait for a subdevice to report `OP` after `WriteOp` before re-inspecting
    /// (clamped to `>= 1 ms`).
    pub op_confirm_timeout: Duration,
    /// Number of consecutive error-free cyclic `tx_rx_dc` exchanges required before sending
    /// `FPRD`/`FPWR` recovery frames.
    pub stable_cycles_before_recovery: u32,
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
        }
    }
}

/// Classification of an AL register `FPRD` read failure during OP recovery inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlReadError {
    WorkingCounter,
    Timeout,
    Transport,
}

impl fmt::Display for AlReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkingCounter => f.write_str("working counter mismatch"),
            Self::Timeout => f.write_str("PDU timeout"),
            Self::Transport => f.write_str("transport error"),
        }
    }
}

/// Concrete reason why a subdevice entered temporary or permanent OP recovery lockout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockoutReason {
    InspectReadRetriesExhausted,
    NotInSafeOp,
    StatusCodeReadRetriesExhausted,
    UnrecoverableAlStatusCode,
    AckWriteRetriesExhausted,
    FlappingBudgetExhausted,
    AttemptBudgetExhausted,
}

impl fmt::Display for LockoutReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InspectReadRetriesExhausted => {
                f.write_str("inspect register read retry limit exhausted")
            }
            Self::NotInSafeOp => f.write_str("subdevice is not in SafeOp"),
            Self::StatusCodeReadRetriesExhausted => {
                f.write_str("failed to read AL status code while ERR flag was set")
            }
            Self::UnrecoverableAlStatusCode => {
                f.write_str("AL status code is not in recoverable communication allowlist")
            }
            Self::AckWriteRetriesExhausted => {
                f.write_str("AL error acknowledge write retry limit exhausted")
            }
            Self::FlappingBudgetExhausted => {
                f.write_str("recovery flapping circuit-breaker budget exhausted")
            }
            Self::AttemptBudgetExhausted => {
                f.write_str("recovery circuit-breaker budget exhausted")
            }
        }
    }
}

/// Distinguishes `AL Control` acknowledge writes from `OP` request writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryWriteKind {
    Ack,
    OpRequest,
}

/// Outcome of an `AL Control` `FPWR` write during OP recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryWriteOutcome {
    Succeeded,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    InspectStatus { index: usize },
    InspectCode { index: usize },
    WriteAck { index: usize },
    WriteOp { index: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InspectDecision {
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
        reason: LockoutReason,
    },
    RetryReadFailure {
        inspect_failures: u32,
        error: AlReadError,
    },
    RetryLater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryEvent {
    Recovered {
        index: usize,
        outage_attempts: u32,
        downtime: Duration,
        last_status_code: Option<AlStatusCode>,
    },
    /// Emitted only when a slot enters permanent [`SlotPhase::LockedOut`] (never on temporary
    /// `BudgetLockedOut` cooldowns).
    LockedOut {
        index: usize,
        state: Option<SubDeviceState>,
        error_flag: bool,
        status_code: Option<AlStatusCode>,
        reason: LockoutReason,
    },
}

const fn clamp_at_least_one(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}

const fn clamp_tracked_limit(value: u32) -> u32 {
    let max = MAX_TRACKED_ATTEMPTS as u32;
    if value == 0 {
        1
    } else if value > max {
        max
    } else {
        value
    }
}

const fn clamp_min_duration(value: Duration, min: Duration) -> Duration {
    if value.as_nanos() < min.as_nanos() {
        min
    } else {
        value
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryMode {
    LiveOp,
    StartupRamp,
}

/// Fixed-capacity per-subdevice state machine coordinating bounded `SAFE-OP -> OP` recovery.
pub(crate) struct OpRecoveryTracker {
    config: OpRecoveryConfig,
    mode: RecoveryMode,
    slots: [SlotState; MAX_SUBDEVICES],
    next_poll_index: usize,
}

impl OpRecoveryTracker {
    pub(crate) const fn new(config: OpRecoveryConfig) -> Self {
        Self::with_mode(config, RecoveryMode::LiveOp)
    }

    pub(crate) const fn new_startup_ramp(config: OpRecoveryConfig) -> Self {
        Self::with_mode(config, RecoveryMode::StartupRamp)
    }

    const fn with_mode(config: OpRecoveryConfig, mode: RecoveryMode) -> Self {
        let sanitized = OpRecoveryConfig {
            max_attempts: clamp_tracked_limit(config.max_attempts),
            max_recoveries_in_window: clamp_tracked_limit(config.max_recoveries_in_window),
            max_inspect_retries: clamp_at_least_one(config.max_inspect_retries),
            window: clamp_min_duration(config.window, MIN_BUDGET_COOLDOWN),
            op_confirm_timeout: clamp_min_duration(config.op_confirm_timeout, MIN_BUDGET_COOLDOWN),
            ..config
        };
        Self {
            config: sanitized,
            mode,
            slots: [const { SlotState::new() }; MAX_SUBDEVICES],
            next_poll_index: 0,
        }
    }

    /// Returns `true` when at least one slot is actively recovering or awaiting confirmation.
    pub(crate) fn has_active_work(&self) -> bool {
        self.slots.iter().any(|slot| {
            !matches!(
                slot.phase,
                SlotPhase::Idle | SlotPhase::BudgetLockedOut { .. } | SlotPhase::LockedOut
            )
        })
    }

    /// Returns `true` when any slot is not `Idle` (including locked-out slots) or holds a pending event.
    pub(crate) fn has_non_idle_slots(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.pending_event.is_some() || !matches!(slot.phase, SlotPhase::Idle))
    }

    #[cfg(test)]
    pub(crate) fn is_locked_out(&self, index: usize) -> bool {
        self.slots.get(index).is_some_and(|slot| {
            matches!(
                slot.phase,
                SlotPhase::BudgetLockedOut { .. } | SlotPhase::LockedOut
            )
        })
    }

    /// Updates slot states from cyclic `TxRxResponse::subdevice_states` with zero heap allocations.
    pub(crate) fn observe_states(&mut self, states: &[SubDeviceState], now: Instant) {
        let count = states.len().min(MAX_SUBDEVICES);
        for (index, &state) in states.iter().take(count).enumerate() {
            self.observe_slot(index, state, now);
        }
    }

    pub(crate) fn take_event(&mut self) -> Option<RecoveryEvent> {
        for slot in &mut self.slots {
            if let Some(event) = slot.pending_event.take() {
                return Some(event);
            }
        }
        None
    }

    /// Selects at most one ready register operation across all subdevices in round-robin order.
    pub(crate) fn next_action(&mut self, now: Instant) -> Option<RecoveryAction> {
        if !self.config.enabled {
            return None;
        }

        for offset in 0..MAX_SUBDEVICES {
            let index = (self.next_poll_index + offset) % MAX_SUBDEVICES;
            let Some(action) = self.slots[index].ready_action(index, now) else {
                continue;
            };
            self.next_poll_index = (index + 1) % MAX_SUBDEVICES;
            return Some(action);
        }

        None
    }

    pub(crate) fn on_inspect_status_result(
        &mut self,
        index: usize,
        al_status: Result<u16, AlReadError>,
        now: Instant,
    ) -> InspectDecision {
        let Some(slot) = self.slots.get(index) else {
            return InspectDecision::RetryLater;
        };
        if !matches!(slot.phase, SlotPhase::NeedInspectStatus { .. }) {
            return InspectDecision::RetryLater;
        }
        al_status
            .map(|raw_status| self.evaluate_inspected_status(index, raw_status, now))
            .unwrap_or_else(|error| self.handle_status_read_failure(index, error, now))
    }

    pub(crate) fn on_inspect_code_result(
        &mut self,
        index: usize,
        al_status_code: Result<AlStatusCode, AlReadError>,
        now: Instant,
    ) -> InspectDecision {
        let Some(slot) = self.slots.get(index) else {
            return InspectDecision::RetryLater;
        };
        let SlotPhase::NeedInspectCode { raw_al_status } = slot.phase else {
            return InspectDecision::RetryLater;
        };
        al_status_code
            .map(|code| self.evaluate_inspected_code(index, raw_al_status, code, now))
            .unwrap_or_else(|error| self.handle_code_read_failure(index, error, now))
    }

    fn handle_status_read_failure(
        &mut self,
        index: usize,
        error: AlReadError,
        now: Instant,
    ) -> InspectDecision {
        let max_inspect_retries = self.config.max_inspect_retries;
        let step_interval = self.config.step_interval;
        self.slots[index].handle_status_read_failure(
            index,
            error,
            max_inspect_retries,
            step_interval,
            now,
        )
    }

    fn evaluate_inspected_status(
        &mut self,
        index: usize,
        raw_status: u16,
        now: Instant,
    ) -> InspectDecision {
        let slot = &mut self.slots[index];
        let (state, error_flag) = decode_al_status(raw_status);
        if state == Some(SubDeviceState::Op) {
            slot.complete_recovery(index, now);
            return InspectDecision::RetryLater;
        }

        if state != Some(SubDeviceState::SafeOp) {
            return slot.lock_out_permanent(PermanentLockoutArgs {
                index,
                state,
                error_flag,
                status_code: None,
                reason: LockoutReason::NotInSafeOp,
            });
        }

        if error_flag {
            slot.inspect_failures = 0;
            slot.phase = SlotPhase::NeedInspectCode {
                raw_al_status: raw_status,
            };
            return InspectDecision::NeedsCode {
                raw_al_status: raw_status,
            };
        }

        slot.inspect_failures = 0;
        slot.ack_attempts_without_clear = 0;
        if self.mode == RecoveryMode::StartupRamp && !slot.needs_op_after_ack {
            slot.phase = SlotPhase::NeedInspectStatus {
                since: now,
                delay: self.config.op_confirm_timeout,
            };
            return InspectDecision::RetryLater;
        }
        let last_status_code = slot.last_status_code;
        if let Some(decision) =
            self.check_recovery_budget(index, state, false, last_status_code, now)
        {
            return decision;
        }

        self.slots[index].phase = SlotPhase::NeedOpRequest;
        InspectDecision::NeedsOpRequest {
            raw_al_status: raw_status,
        }
    }

    fn handle_code_read_failure(
        &mut self,
        index: usize,
        error: AlReadError,
        now: Instant,
    ) -> InspectDecision {
        let max_inspect_retries = self.config.max_inspect_retries;
        let step_interval = self.config.step_interval;
        self.slots[index].handle_code_read_failure(
            index,
            error,
            max_inspect_retries,
            step_interval,
            now,
        )
    }

    fn evaluate_inspected_code(
        &mut self,
        index: usize,
        raw_al_status: u16,
        code: AlStatusCode,
        now: Instant,
    ) -> InspectDecision {
        let slot = &mut self.slots[index];
        slot.inspect_failures = 0;
        slot.code_read_failures = 0;
        slot.last_status_code = Some(code);
        if !is_recoverable_al_status_code(code) {
            return slot.lock_out_permanent(PermanentLockoutArgs {
                index,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(code),
                reason: LockoutReason::UnrecoverableAlStatusCode,
            });
        }

        if let Some(decision) =
            self.check_recovery_budget(index, Some(SubDeviceState::SafeOp), true, Some(code), now)
        {
            return decision;
        }

        self.slots[index].phase = SlotPhase::NeedAck;
        InspectDecision::NeedsAck {
            raw_al_status,
            status_code: Some(code),
        }
    }

    pub(crate) fn on_write_result(
        &mut self,
        index: usize,
        kind: RecoveryWriteKind,
        outcome: RecoveryWriteOutcome,
        now: Instant,
    ) {
        match kind {
            RecoveryWriteKind::Ack => self.handle_ack_write_result(index, outcome, now),
            RecoveryWriteKind::OpRequest => self.handle_op_write_result(index, outcome, now),
        }
    }

    fn observe_slot(&mut self, index: usize, state: SubDeviceState, now: Instant) {
        let slot = &mut self.slots[index];
        if state == SubDeviceState::Op {
            if !matches!(slot.phase, SlotPhase::Idle) {
                slot.complete_recovery(index, now);
            }
            return;
        }

        if !self.config.enabled {
            return;
        }

        match slot.phase {
            SlotPhase::Idle => {
                slot.dropped_at = Some(now);
                slot.inspect_failures = 0;
                slot.code_read_failures = 0;
                slot.ack_failures = 0;
                slot.ack_attempts_without_clear = 0;
                slot.needs_op_after_ack = false;
                slot.last_status_code = None;
                slot.phase = SlotPhase::NeedInspectStatus {
                    since: now,
                    delay: Duration::ZERO,
                };
            }
            SlotPhase::NeedInspectCode { .. }
            | SlotPhase::NeedAck
            | SlotPhase::NeedOpRequest
            | SlotPhase::WaitingForOp { .. }
            | SlotPhase::BudgetLockedOut { .. }
                if state != SubDeviceState::SafeOp =>
            {
                // Subdevice left SafeOp (e.g. dropped to PreOp/Init) during recovery or cooldown;
                // re-inspect immediately so we never write SafeOp+Ack to PreOp or stall in cooldown.
                slot.phase = SlotPhase::NeedInspectStatus {
                    since: now,
                    delay: Duration::ZERO,
                };
            }
            SlotPhase::WaitingForOp { requested_at }
                if now.saturating_duration_since(requested_at)
                    >= self.config.op_confirm_timeout =>
            {
                slot.phase = SlotPhase::NeedInspectStatus {
                    since: now,
                    delay: Duration::ZERO,
                };
            }
            SlotPhase::BudgetLockedOut {
                locked_at,
                cooldown,
            } if now.saturating_duration_since(locked_at) >= cooldown => {
                slot.outage_attempts = 0;
                slot.inspect_failures = 0;
                slot.code_read_failures = 0;
                slot.ack_failures = 0;
                slot.ack_attempts_without_clear = 0;
                slot.phase = SlotPhase::NeedInspectStatus {
                    since: now,
                    delay: Duration::ZERO,
                };
            }
            _ => {}
        }
    }

    fn budget_cooldown(&self) -> Duration {
        self.config
            .window
            .max(self.config.step_interval)
            .max(MIN_BUDGET_COOLDOWN)
    }

    fn check_recovery_budget(
        &mut self,
        index: usize,
        state: Option<SubDeviceState>,
        error_flag: bool,
        status_code: Option<AlStatusCode>,
        now: Instant,
    ) -> Option<InspectDecision> {
        let cooldown = self.budget_cooldown();
        let mode = self.mode;
        let max_recoveries = self
            .config
            .max_recoveries_in_window
            .min(MAX_TRACKED_ATTEMPTS as u32);
        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        let slot = &mut self.slots[index];

        if slot.recoveries_in_window(now, self.config.window) >= max_recoveries {
            return Some(slot.lock_out_permanent(PermanentLockoutArgs {
                index,
                state,
                error_flag,
                status_code,
                reason: LockoutReason::FlappingBudgetExhausted,
            }));
        }

        if slot.outage_attempts >= max_attempts || slot.ack_attempts_without_clear >= max_attempts {
            return Some(if mode == RecoveryMode::StartupRamp {
                slot.lock_out_permanent(PermanentLockoutArgs {
                    index,
                    state,
                    error_flag,
                    status_code,
                    reason: LockoutReason::AttemptBudgetExhausted,
                })
            } else {
                slot.exhaust_attempt_budget(index, state, error_flag, status_code, now, cooldown)
            });
        }

        None
    }

    fn handle_ack_write_result(
        &mut self,
        index: usize,
        outcome: RecoveryWriteOutcome,
        now: Instant,
    ) {
        let max_inspect_retries = self.config.max_inspect_retries;
        let step_interval = self.config.step_interval;
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        if !matches!(slot.phase, SlotPhase::NeedAck) {
            return;
        }

        if outcome == RecoveryWriteOutcome::Succeeded {
            slot.inspect_failures = 0;
            slot.ack_failures = 0;
            slot.ack_attempts_without_clear = slot.ack_attempts_without_clear.saturating_add(1);
            slot.needs_op_after_ack = true;
            slot.phase = SlotPhase::NeedInspectStatus {
                since: now,
                delay: step_interval,
            };
            return;
        }

        slot.ack_failures = slot.ack_failures.saturating_add(1);
        if slot.ack_failures >= max_inspect_retries {
            let status_code = slot.last_status_code;
            slot.lock_out_permanent(PermanentLockoutArgs {
                index,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code,
                reason: LockoutReason::AckWriteRetriesExhausted,
            });
            return;
        }

        slot.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: step_interval,
        };
    }

    fn handle_op_write_result(
        &mut self,
        index: usize,
        outcome: RecoveryWriteOutcome,
        now: Instant,
    ) {
        let cooldown = self.budget_cooldown();
        let mode = self.mode;
        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        let step_interval = self.config.step_interval;
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        if !matches!(slot.phase, SlotPhase::NeedOpRequest) {
            return;
        }

        slot.outage_attempts = slot.outage_attempts.saturating_add(1);
        if outcome == RecoveryWriteOutcome::Succeeded {
            slot.needs_op_after_ack = false;
            slot.phase = SlotPhase::WaitingForOp { requested_at: now };
            return;
        }

        if slot.outage_attempts >= max_attempts {
            let status_code = slot.last_status_code;
            _ = if mode == RecoveryMode::StartupRamp {
                slot.lock_out_permanent(PermanentLockoutArgs {
                    index,
                    state: Some(SubDeviceState::SafeOp),
                    error_flag: false,
                    status_code,
                    reason: LockoutReason::AttemptBudgetExhausted,
                })
            } else {
                slot.exhaust_attempt_budget(
                    index,
                    Some(SubDeviceState::SafeOp),
                    false,
                    status_code,
                    now,
                    cooldown,
                )
            };
            return;
        }

        slot.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: step_interval,
        };
    }
}

/// Allowlist of transient bus/sync AL status codes eligible for automatic `SAFE-OP -> OP` recovery.
fn is_recoverable_al_status_code(code: AlStatusCode) -> bool {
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
enum SlotPhase {
    Idle,
    NeedInspectStatus {
        since: Instant,
        delay: Duration,
    },
    NeedInspectCode {
        raw_al_status: u16,
    },
    NeedAck,
    NeedOpRequest,
    WaitingForOp {
        requested_at: Instant,
    },
    BudgetLockedOut {
        locked_at: Instant,
        cooldown: Duration,
    },
    LockedOut,
}

struct PermanentLockoutArgs {
    index: usize,
    state: Option<SubDeviceState>,
    error_flag: bool,
    status_code: Option<AlStatusCode>,
    reason: LockoutReason,
}

#[derive(Clone, Debug)]
struct SlotState {
    phase: SlotPhase,
    outage_attempts: u32,
    budget_lockouts: u32,
    recoveries: [Option<Instant>; MAX_TRACKED_ATTEMPTS],
    next_recovery_slot: usize,
    inspect_failures: u32,
    code_read_failures: u32,
    ack_failures: u32,
    ack_attempts_without_clear: u32,
    needs_op_after_ack: bool,
    dropped_at: Option<Instant>,
    last_status_code: Option<AlStatusCode>,
    pending_event: Option<RecoveryEvent>,
}

impl SlotState {
    const fn new() -> Self {
        Self {
            phase: SlotPhase::Idle,
            outage_attempts: 0,
            budget_lockouts: 0,
            recoveries: [None; MAX_TRACKED_ATTEMPTS],
            next_recovery_slot: 0,
            inspect_failures: 0,
            code_read_failures: 0,
            ack_failures: 0,
            ack_attempts_without_clear: 0,
            needs_op_after_ack: false,
            dropped_at: None,
            last_status_code: None,
            pending_event: None,
        }
    }

    fn ready_action(&self, index: usize, now: Instant) -> Option<RecoveryAction> {
        match self.phase {
            SlotPhase::NeedInspectStatus { since, delay }
                if now.saturating_duration_since(since) >= delay =>
            {
                Some(RecoveryAction::InspectStatus { index })
            }
            SlotPhase::NeedInspectCode { .. } => Some(RecoveryAction::InspectCode { index }),
            SlotPhase::NeedAck => Some(RecoveryAction::WriteAck { index }),
            SlotPhase::NeedOpRequest => Some(RecoveryAction::WriteOp { index }),
            _ => None,
        }
    }

    fn complete_recovery(&mut self, index: usize, now: Instant) {
        let downtime = self.dropped_at.map_or(Duration::ZERO, |dropped| {
            now.saturating_duration_since(dropped)
        });
        let attempts = self.outage_attempts;
        if attempts > 0 {
            self.record_recovery(now);
        }
        self.pending_event = Some(RecoveryEvent::Recovered {
            index,
            outage_attempts: attempts,
            downtime,
            last_status_code: self.last_status_code,
        });
        self.phase = SlotPhase::Idle;
        self.outage_attempts = 0;
        self.budget_lockouts = 0;
        self.inspect_failures = 0;
        self.code_read_failures = 0;
        self.ack_failures = 0;
        self.ack_attempts_without_clear = 0;
        self.needs_op_after_ack = false;
        self.dropped_at = None;
        self.last_status_code = None;
    }

    /// Allows one temporary cooldown after the first attempt-budget exhaustion; a second
    /// exhaustion without returning to OP escalates permanently so broken terminals cannot loop.
    fn exhaust_attempt_budget(
        &mut self,
        index: usize,
        state: Option<SubDeviceState>,
        error_flag: bool,
        status_code: Option<AlStatusCode>,
        now: Instant,
        cooldown: Duration,
    ) -> InspectDecision {
        if self.budget_lockouts >= 1 {
            return self.lock_out_permanent(PermanentLockoutArgs {
                index,
                state,
                error_flag,
                status_code,
                reason: LockoutReason::AttemptBudgetExhausted,
            });
        }
        self.budget_lockouts = self.budget_lockouts.saturating_add(1);
        self.phase = SlotPhase::BudgetLockedOut {
            locked_at: now,
            cooldown,
        };
        InspectDecision::LockedOut {
            state,
            error_flag,
            status_code,
            reason: LockoutReason::AttemptBudgetExhausted,
        }
    }

    fn lock_out_permanent(&mut self, args: PermanentLockoutArgs) -> InspectDecision {
        self.inspect_failures = 0;
        self.code_read_failures = 0;
        self.ack_failures = 0;
        self.ack_attempts_without_clear = 0;
        self.phase = SlotPhase::LockedOut;
        self.pending_event = Some(RecoveryEvent::LockedOut {
            index: args.index,
            state: args.state,
            error_flag: args.error_flag,
            status_code: args.status_code,
            reason: args.reason,
        });
        InspectDecision::LockedOut {
            state: args.state,
            error_flag: args.error_flag,
            status_code: args.status_code,
            reason: args.reason,
        }
    }

    fn handle_status_read_failure(
        &mut self,
        index: usize,
        error: AlReadError,
        max_inspect_retries: u32,
        step_interval: Duration,
        now: Instant,
    ) -> InspectDecision {
        self.inspect_failures = self.inspect_failures.saturating_add(1);
        if self.inspect_failures >= max_inspect_retries {
            return self.lock_out_permanent(PermanentLockoutArgs {
                index,
                state: None,
                error_flag: false,
                status_code: None,
                reason: LockoutReason::InspectReadRetriesExhausted,
            });
        }
        self.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: step_interval,
        };
        InspectDecision::RetryReadFailure {
            inspect_failures: self.inspect_failures,
            error,
        }
    }

    fn handle_code_read_failure(
        &mut self,
        index: usize,
        error: AlReadError,
        max_inspect_retries: u32,
        step_interval: Duration,
        now: Instant,
    ) -> InspectDecision {
        self.code_read_failures = self.code_read_failures.saturating_add(1);
        if self.code_read_failures >= max_inspect_retries {
            return self.lock_out_permanent(PermanentLockoutArgs {
                index,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: None,
                reason: LockoutReason::StatusCodeReadRetriesExhausted,
            });
        }
        self.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: step_interval,
        };
        InspectDecision::RetryReadFailure {
            inspect_failures: self.code_read_failures,
            error,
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

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use ethercrab::AlStatusCode;
    use ethercrab::SubDeviceState;

    use super::AlReadError;
    use super::InspectDecision;
    use super::LockoutReason;
    use super::OpRecoveryConfig;
    use super::OpRecoveryTracker;
    use super::RecoveryAction;
    use super::RecoveryEvent;
    use super::RecoveryWriteKind;
    use super::RecoveryWriteOutcome;

    fn test_tracker(max_attempts: u32, max_inspect_retries: u32) -> OpRecoveryTracker {
        OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts,
            max_recoveries_in_window: max_attempts,
            max_inspect_retries,
            ..OpRecoveryConfig::default()
        })
    }

    fn drive_clean_safeop_write_op(
        tracker: &mut OpRecoveryTracker,
        index: usize,
        t: Instant,
        outcome: RecoveryWriteOutcome,
    ) {
        assert_eq!(
            tracker.on_inspect_status_result(index, Ok(0x0004), t),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004
            }
        );
        tracker.on_write_result(index, RecoveryWriteKind::OpRequest, outcome, t);
    }

    fn drive_err_ack(
        tracker: &mut OpRecoveryTracker,
        index: usize,
        code: AlStatusCode,
        outcome: RecoveryWriteOutcome,
        t: Instant,
    ) {
        assert_eq!(
            tracker.on_inspect_status_result(index, Ok(0x0014), t),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(index, Ok(code), t),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(code),
            }
        );
        tracker.on_write_result(index, RecoveryWriteKind::Ack, outcome, t);
    }

    #[test]
    fn happy_path_safeop_err_inspect_code_ack_then_op() {
        let mut tracker = test_tracker(3, 60);
        let t0 = Instant::now();

        tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        drive_err_ack(
            &mut tracker,
            0,
            AlStatusCode::SyncManagerWatchdog,
            RecoveryWriteOutcome::Succeeded,
            t0,
        );
        assert_eq!(tracker.next_action(t0 + Duration::from_millis(49)), None);

        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            tracker.next_action(t1),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        drive_clean_safeop_write_op(&mut tracker, 0, t1, RecoveryWriteOutcome::Succeeded);
        assert_eq!(tracker.next_action(t1), None);

        tracker.observe_states(&[SubDeviceState::Op], t1 + Duration::from_millis(20));
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 1,
                downtime: Duration::from_millis(70),
                last_status_code: Some(AlStatusCode::SyncManagerWatchdog),
            })
        );
        assert!(!tracker.has_active_work());
    }

    #[test]
    fn unrecoverable_al_code_and_non_safeop_emit_permanent_lockout() {
        let t0 = Instant::now();
        for forbidden in [
            AlStatusCode::FatalSyncError,
            AlStatusCode::InvalidOutputConfiguration,
            AlStatusCode::Unknown(0x9999),
        ] {
            let mut tracker = test_tracker(3, 60);
            tracker.observe_states(&[SubDeviceState::SafeOp], t0);
            _ = tracker.on_inspect_status_result(0, Ok(0x0014), t0);
            assert!(matches!(
                tracker.on_inspect_code_result(0, Ok(forbidden), t0),
                InspectDecision::LockedOut {
                    status_code: Some(c),
                    reason: LockoutReason::UnrecoverableAlStatusCode,
                    ..
                } if c == forbidden
            ));
            assert!(tracker.is_locked_out(0));
            assert!(matches!(
                tracker.take_event(),
                Some(RecoveryEvent::LockedOut {
                    reason: LockoutReason::UnrecoverableAlStatusCode,
                    ..
                })
            ));
        }

        for bad_state in [0x0001u16, 0x0002u16] {
            let mut tracker = test_tracker(3, 60);
            tracker.observe_states(&[SubDeviceState::PreOp], t0);
            assert!(matches!(
                tracker.on_inspect_status_result(0, Ok(bad_state), t0),
                InspectDecision::LockedOut {
                    reason: LockoutReason::NotInSafeOp,
                    ..
                }
            ));
            assert!(matches!(
                tracker.take_event(),
                Some(RecoveryEvent::LockedOut {
                    reason: LockoutReason::NotInSafeOp,
                    ..
                })
            ));
        }
    }

    #[test]
    fn failed_ack_preserves_op_budget_and_exhausts_into_permanent_lockout() {
        let mut tracker = test_tracker(1, 3);
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], t0);

        for i in 0..2u64 {
            drive_err_ack(
                &mut tracker,
                0,
                AlStatusCode::SyncManagerWatchdog,
                RecoveryWriteOutcome::Failed,
                t0 + Duration::from_millis(i * 50),
            );
            assert!(!tracker.is_locked_out(0));
        }
        // OP budget of 1 is untouched after failed ACKs.
        let t_ok = t0 + Duration::from_millis(150);
        drive_clean_safeop_write_op(&mut tracker, 0, t_ok, RecoveryWriteOutcome::Succeeded);
        tracker.observe_states(&[SubDeviceState::Op], t_ok);
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                outage_attempts: 1,
                ..
            })
        ));

        // Exhausting max_inspect_retries on WriteAck emits permanent lockout.
        let mut ack_tracker = test_tracker(1, 3);
        let mut t = t0;
        ack_tracker.observe_states(&[SubDeviceState::SafeOp], t);
        for _ in 0..3 {
            drive_err_ack(
                &mut ack_tracker,
                0,
                AlStatusCode::SyncManagerWatchdog,
                RecoveryWriteOutcome::Failed,
                t,
            );
            t += Duration::from_millis(50);
        }
        assert!(ack_tracker.is_locked_out(0));
        assert!(matches!(
            ack_tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::AckWriteRetriesExhausted,
                ..
            })
        ));
    }

    #[test]
    fn status_and_code_read_failures_exhaust_independently_into_permanent_lockout() {
        let mut tracker = test_tracker(1, 3);
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], t0);

        // Two status failures, then a good status resets inspect_failures without resetting code_read_failures.
        assert!(matches!(
            tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                ..
            }
        ));
        assert!(matches!(
            tracker.on_inspect_status_result(
                0,
                Err(AlReadError::Timeout),
                t0 + Duration::from_millis(50)
            ),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2,
                ..
            }
        ));
        _ = tracker.on_inspect_status_result(0, Ok(0x0014), t0 + Duration::from_millis(100));
        assert!(matches!(
            tracker.on_inspect_code_result(
                0,
                Err(AlReadError::WorkingCounter),
                t0 + Duration::from_millis(100)
            ),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                ..
            }
        ));

        for step in 1..=3u64 {
            let t = t0 + Duration::from_millis((step + 2) * 50);
            let decision = tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t);
            assert_eq!(
                matches!(
                    decision,
                    InspectDecision::LockedOut {
                        reason: LockoutReason::InspectReadRetriesExhausted,
                        ..
                    }
                ),
                step == 3
            );
        }
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::InspectReadRetriesExhausted,
                ..
            })
        ));

        // Exhausting AlStatusCode reads emits StatusCodeReadRetriesExhausted.
        let mut code_tracker = test_tracker(3, 3);
        code_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        for attempt in 0..3u64 {
            let t = t0 + Duration::from_millis(attempt * 50);
            _ = code_tracker.on_inspect_status_result(0, Ok(0x0014), t);
            let decision =
                code_tracker.on_inspect_code_result(0, Err(AlReadError::WorkingCounter), t);
            assert_eq!(
                matches!(
                    decision,
                    InspectDecision::LockedOut {
                        reason: LockoutReason::StatusCodeReadRetriesExhausted,
                        ..
                    }
                ),
                attempt == 2
            );
        }
        assert!(matches!(
            code_tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::StatusCodeReadRetriesExhausted,
                ..
            })
        ));
    }

    #[test]
    fn attempt_budget_exhaustion_cools_down_once_then_escalates_permanently() {
        let t0 = Instant::now();

        // Persistent SafeOp+ERR hits 1st BudgetLockedOut cooldown, then escalates permanently on 2nd.
        let mut ack_tracker = test_tracker(2, 10);
        ack_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        for i in 0..2u64 {
            drive_err_ack(
                &mut ack_tracker,
                0,
                AlStatusCode::PllError,
                RecoveryWriteOutcome::Succeeded,
                t0 + Duration::from_millis(i * 50),
            );
        }
        let t_lim = t0 + Duration::from_millis(100);
        _ = ack_tracker.on_inspect_status_result(0, Ok(0x0014), t_lim);
        assert!(matches!(
            ack_tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t_lim),
            InspectDecision::LockedOut {
                reason: LockoutReason::AttemptBudgetExhausted,
                ..
            }
        ));
        assert!(ack_tracker.is_locked_out(0));
        assert_eq!(ack_tracker.take_event(), None);

        // After cooldown, a 2nd attempt exhaustion without recovering escalates permanently.
        let t_cool = t_lim + Duration::from_secs(60);
        ack_tracker.observe_states(&[SubDeviceState::SafeOp], t_cool);
        assert!(!ack_tracker.is_locked_out(0));
        for i in 0..2u64 {
            drive_err_ack(
                &mut ack_tracker,
                0,
                AlStatusCode::PllError,
                RecoveryWriteOutcome::Succeeded,
                t_cool + Duration::from_millis(i * 50),
            );
        }
        let t_esc = t_cool + Duration::from_millis(100);
        _ = ack_tracker.on_inspect_status_result(0, Ok(0x0014), t_esc);
        _ = ack_tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t_esc);
        assert!(matches!(
            ack_tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::AttemptBudgetExhausted,
                ..
            })
        ));

        // Failed WriteOp also cools down once and escalates permanently on the 2nd exhaustion.
        let mut op_tracker = test_tracker(1, 10);
        op_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        drive_clean_safeop_write_op(&mut op_tracker, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(op_tracker.is_locked_out(0));
        assert_eq!(op_tracker.take_event(), None);
        let t_retry = t0 + Duration::from_secs(60);
        op_tracker.observe_states(&[SubDeviceState::SafeOp], t_retry);
        drive_clean_safeop_write_op(&mut op_tracker, 0, t_retry, RecoveryWriteOutcome::Failed);
        assert!(matches!(
            op_tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::AttemptBudgetExhausted,
                ..
            })
        ));
    }

    #[test]
    fn op_with_err_stale_phase_drop_flapping_escalation_and_zero_config() {
        let mut tracker = test_tracker(2, 60);
        let t0 = Instant::now();

        // Recovery #1: terminal reports OP+ERR (0x0018) on inspect -> completes recovery instead of NotInSafeOp abort.
        tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        drive_clean_safeop_write_op(&mut tracker, 0, t0, RecoveryWriteOutcome::Succeeded);
        let t1 = t0 + Duration::from_secs(1);
        tracker.observe_states(&[SubDeviceState::SafeOp], t1);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0018), t1),
            InspectDecision::RetryLater
        );
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 1,
                downtime: Duration::from_secs(1),
                last_status_code: None,
            })
        );
        assert!(!tracker.has_non_idle_slots());

        // Recovery #2 fills max_recoveries_in_window = 2.
        let t2 = t1 + Duration::from_secs(2);
        tracker.observe_states(&[SubDeviceState::SafeOp], t2);
        drive_clean_safeop_write_op(&mut tracker, 0, t2, RecoveryWriteOutcome::Succeeded);
        tracker.observe_states(&[SubDeviceState::Op], t2 + Duration::from_millis(20));
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered { .. })
        ));

        // 3rd dropout within 60 s escalates immediately to permanent FlappingBudgetExhausted lockout.
        let t3 = t2 + Duration::from_secs(2);
        tracker.observe_states(&[SubDeviceState::SafeOp], t3);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t3),
            InspectDecision::LockedOut {
                reason: LockoutReason::FlappingBudgetExhausted,
                ..
            }
        ));
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                reason: LockoutReason::FlappingBudgetExhausted,
                ..
            })
        ));
        tracker.observe_states(&[SubDeviceState::SafeOp], t3 + Duration::from_secs(120));
        assert!(tracker.is_locked_out(0));

        // Stale NeedAck invalidated when cyclic state drops to PreOp (never writes 0x0014 to PreOp).
        let mut drop_tracker = test_tracker(3, 10);
        drop_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        _ = drop_tracker.on_inspect_status_result(0, Ok(0x0014), t0);
        _ = drop_tracker.on_inspect_code_result(0, Ok(AlStatusCode::SyncManagerWatchdog), t0);
        assert_eq!(
            drop_tracker.next_action(t0),
            Some(RecoveryAction::WriteAck { index: 0 })
        );
        drop_tracker.observe_states(&[SubDeviceState::PreOp], t0 + Duration::from_millis(1));
        assert_eq!(
            drop_tracker.next_action(t0 + Duration::from_millis(1)),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );

        // Zero-valued config limits (u32 and Duration) are sanitized to safe minimums.
        let mut zero_tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 0,
            max_recoveries_in_window: 0,
            max_inspect_retries: 0,
            window: Duration::ZERO,
            op_confirm_timeout: Duration::ZERO,
            ..OpRecoveryConfig::default()
        });
        zero_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        assert!(matches!(
            zero_tracker.on_inspect_status_result(0, Ok(0x0004), t0),
            InspectDecision::NeedsOpRequest { .. }
        ));
        assert_eq!(
            zero_tracker.next_action(t0),
            Some(RecoveryAction::WriteOp { index: 0 })
        );
        zero_tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Succeeded,
            t0,
        );
        // Clamped op_confirm_timeout >= 1 ms prevents instant re-inspect at t0.
        zero_tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        assert_eq!(zero_tracker.next_action(t0), None);
        // Dropping to Init while WaitingForOp immediately forces re-inspection.
        zero_tracker.observe_states(&[SubDeviceState::Init], t0);
        assert_eq!(
            zero_tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );

        // Disabled recovery emits no actions and keeps slots idle even when subdevices drop.
        let mut disabled = OpRecoveryTracker::new(OpRecoveryConfig::default());
        disabled.observe_states(&[SubDeviceState::SafeOp, SubDeviceState::Init], t0);
        assert!(!disabled.has_active_work());
        assert!(!disabled.has_non_idle_slots());
        assert_eq!(disabled.next_action(t0), None);
    }

    #[test]
    fn round_robin_and_budget_cooldown_do_not_clear_permanent_lockout() {
        let mut tracker = test_tracker(1, 60);
        let t0 = Instant::now();
        let two_safeop = [SubDeviceState::SafeOp, SubDeviceState::SafeOp];

        tracker.observe_states(&two_safeop, t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        drive_clean_safeop_write_op(&mut tracker, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);

        // Slot 1 gets scheduled next (round-robin) and hits permanent fatal lockout.
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 1 })
        );
        _ = tracker.on_inspect_status_result(1, Ok(0x0014), t0);
        _ = tracker.on_inspect_code_result(1, Ok(AlStatusCode::FatalSyncError), t0);
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut { index: 1, .. })
        ));
        assert!(!tracker.has_active_work());
        assert!(tracker.has_non_idle_slots());

        // After 61 s cooldown, slot 0 unlocks while slot 1 remains permanently locked out.
        let t_cool = t0 + Duration::from_secs(61);
        tracker.observe_states(&two_safeop, t_cool);
        assert!(!tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));

        // Dropping to Init during BudgetLockedOut immediately triggers re-inspection (no 60 s wait).
        let mut init_drop = test_tracker(1, 60);
        init_drop.observe_states(&[SubDeviceState::SafeOp], t0);
        drive_clean_safeop_write_op(&mut init_drop, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(init_drop.is_locked_out(0));
        init_drop.observe_states(&[SubDeviceState::Init], t0 + Duration::from_millis(5));
        assert_eq!(
            init_drop.next_action(t0 + Duration::from_millis(5)),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
    }

    #[test]
    fn startup_ramp_waits_passively_on_clean_safeop_without_rewriting_op_or_locking_out() {
        let mut tracker = OpRecoveryTracker::new_startup_ramp(OpRecoveryConfig {
            enabled: true,
            max_attempts: 2,
            op_confirm_timeout: Duration::from_millis(1_000),
            step_interval: Duration::from_millis(50),
            ..OpRecoveryConfig::default()
        });
        let mut now = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], now);

        for round in 0..10 {
            assert_eq!(
                tracker.next_action(now),
                Some(RecoveryAction::InspectStatus { index: 0 }),
                "round {round} should only inspect status"
            );
            assert_eq!(
                tracker.on_inspect_status_result(0, Ok(0x0004), now),
                InspectDecision::RetryLater
            );
            assert!(!tracker.is_locked_out(0));
            assert_eq!(tracker.take_event(), None);
            assert_eq!(tracker.next_action(now + Duration::from_millis(999)), None);
            now += Duration::from_millis(1_000);
        }

        tracker.observe_states(&[SubDeviceState::Op], now);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 0,
                downtime: Duration::from_secs(10),
                last_status_code: None,
            })
        );
    }

    #[test]
    fn startup_ramp_recovers_pll_error_and_locks_out_permanently_on_exhaustion() {
        let mut tracker = OpRecoveryTracker::new_startup_ramp(OpRecoveryConfig {
            enabled: true,
            max_attempts: 2,
            op_confirm_timeout: Duration::from_millis(1_000),
            step_interval: Duration::from_millis(50),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], t0);

        // Initial clean SafeOp waits passively.
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t0),
            InspectDecision::RetryLater
        );

        // PLL error -> ACK -> clean SafeOp must now emit WriteOp once.
        let t1 = t0 + Duration::from_millis(1_000);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t1),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t1),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::PllError),
            }
        );
        tracker.on_write_result(
            0,
            RecoveryWriteKind::Ack,
            RecoveryWriteOutcome::Succeeded,
            t1,
        );

        let t2 = t1 + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t2),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004
            }
        );
        tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Succeeded,
            t2,
        );

        // Subsequent clean SafeOp returns to passive waiting without spending attempt #2.
        let t3 = t2 + Duration::from_millis(1_000);
        tracker.observe_states(&[SubDeviceState::SafeOp], t3);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t3),
            InspectDecision::RetryLater
        );
        assert!(!tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);

        // Second PLL error uses attempt #2; third PLL error locks out permanently (no 60 s cooldown).
        let t4 = t3 + Duration::from_millis(1_000);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t4),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t4),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::PllError),
            }
        );
        tracker.on_write_result(
            0,
            RecoveryWriteKind::Ack,
            RecoveryWriteOutcome::Succeeded,
            t4,
        );

        let t5 = t4 + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t5),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004
            }
        );
        tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Succeeded,
            t5,
        );

        let t6 = t5 + Duration::from_millis(1_000);
        tracker.observe_states(&[SubDeviceState::SafeOp], t6);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t6),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t6),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::PllError),
                reason: LockoutReason::AttemptBudgetExhausted,
            }
        );
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 0,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::PllError),
                reason: LockoutReason::AttemptBudgetExhausted,
            })
        );
        assert!(!tracker.has_active_work());
    }

    #[test]
    fn startup_ramp_op_write_failure_exhaustion_emits_permanent_lockout() {
        let mut tracker = OpRecoveryTracker::new_startup_ramp(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            step_interval: Duration::from_millis(50),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], t0);
        _ = tracker.on_inspect_status_result(0, Ok(0x0014), t0);
        _ = tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t0);
        tracker.on_write_result(
            0,
            RecoveryWriteKind::Ack,
            RecoveryWriteOutcome::Succeeded,
            t0,
        );

        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t1),
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004
            }
        );
        tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Failed,
            t1,
        );
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 0,
                state: Some(SubDeviceState::SafeOp),
                error_flag: false,
                status_code: Some(AlStatusCode::PllError),
                reason: LockoutReason::AttemptBudgetExhausted,
            })
        );
        assert!(tracker.is_locked_out(0));
        assert!(!tracker.has_active_work());
    }
}
