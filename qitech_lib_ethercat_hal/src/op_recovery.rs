use std::fmt;
use std::time::Duration;
use std::time::Instant;

use ethercrab::AlStatusCode;
use ethercrab::SubDeviceState;

use crate::MAX_SUBDEVICES;
pub use crate::al_diagnostics::AL_STATUS_ERROR_FLAG;
pub use crate::al_diagnostics::AL_STATUS_STATE_MASK;
pub use crate::al_diagnostics::decode_al_status;

/// ETG1000.4 Table 35 AL Control request for SafeOp with error acknowledgement (`0x0014`).
pub const AL_CONTROL_SAFEOP_ACK: u16 = 0x0014;
/// ETG1000.4 Table 35 AL Control request for Op (`0x0008`).
pub const AL_CONTROL_OP: u16 = 0x0008;

/// Maximum number of `WriteOp` attempt timestamps tracked per subdevice in the rolling window.
/// `OpRecoveryConfig::max_attempts` is capped at this value.
pub const MAX_TRACKED_ATTEMPTS: usize = 16;

const MIN_BUDGET_COOLDOWN: Duration = Duration::from_millis(1);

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

/// Vendor and product identity for an EtherCAT subdevice slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubdeviceIdentity {
    pub vendor_id: u32,
    pub product_id: u32,
}

/// Classification of an AL register `FPRD` read failure during OP recovery inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlReadError {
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
pub enum LockoutReason {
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
pub enum RecoveryWriteKind {
    Ack,
    OpRequest,
}

/// Outcome of an `AL Control` `FPWR` write during OP recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryWriteOutcome {
    Succeeded,
    Failed,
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
        reason: LockoutReason,
    },
    RetryReadFailure {
        inspect_failures: u32,
        error: AlReadError,
    },
    RetryLater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryEvent {
    Recovered {
        index: usize,
        outage_attempts: u32,
        downtime: Duration,
        last_status_code: Option<AlStatusCode>,
    },
    /// Emitted only when a slot enters permanent [`SlotPhase::LockedOut`] (never on temporary
    /// `BudgetLockedOut` cooldowns or `NonTargetLockedOut` allowlist skips).
    LockedOut {
        index: usize,
        state: Option<SubDeviceState>,
        error_flag: bool,
        status_code: Option<AlStatusCode>,
        reason: LockoutReason,
    },
    NonTargetLockedOut {
        index: usize,
        state: SubDeviceState,
        vendor_id: u32,
        product_id: u32,
    },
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
            slots: [const { SlotState::new() }; MAX_SUBDEVICES],
            next_poll_index: 0,
        }
    }

    /// Returns `true` when at least one slot is actively recovering or awaiting confirmation.
    pub fn has_active_work(&self) -> bool {
        self.slots.iter().any(|slot| {
            !matches!(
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
        identities: &[SubdeviceIdentity],
        now: Instant,
    ) {
        let count = states.len().min(identities.len()).min(MAX_SUBDEVICES);
        for index in 0..count {
            self.observe_slot(index, states[index], identities[index], now);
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
            let Some(action) = self.slots[index].ready_action(index, now) else {
                continue;
            };
            self.next_poll_index = (index + 1) % MAX_SUBDEVICES;
            return Some(action);
        }

        None
    }

    pub fn on_inspect_status_result(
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

    pub fn on_inspect_code_result(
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
        if state == Some(SubDeviceState::Op) && !error_flag {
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

    pub fn on_write_result(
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

    fn observe_slot(
        &mut self,
        index: usize,
        state: SubDeviceState,
        identity: SubdeviceIdentity,
        now: Instant,
    ) {
        let slot = &mut self.slots[index];
        if state == SubDeviceState::Op {
            slot.on_observed_op(index, now);
            return;
        }

        if !self.config.enabled {
            return;
        }

        match slot.phase {
            SlotPhase::Idle => self.start_slot_recovery(index, state, identity, now),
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

    fn start_slot_recovery(
        &mut self,
        index: usize,
        state: SubDeviceState,
        identity: SubdeviceIdentity,
        now: Instant,
    ) {
        let slot = &mut self.slots[index];
        if !is_identity_allowed(&self.config, identity.vendor_id, identity.product_id) {
            slot.phase = SlotPhase::NonTargetLockedOut;
            slot.pending_event = Some(RecoveryEvent::NonTargetLockedOut {
                index,
                state,
                vendor_id: identity.vendor_id,
                product_id: identity.product_id,
            });
            return;
        }
        slot.dropped_at = Some(now);
        slot.inspect_failures = 0;
        slot.code_read_failures = 0;
        slot.ack_failures = 0;
        slot.ack_attempts_without_clear = 0;
        slot.last_status_code = None;
        slot.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: Duration::ZERO,
        };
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
        let max_recoveries = self
            .config
            .max_recoveries_in_window
            .min(MAX_TRACKED_ATTEMPTS as u32);
        let max_attempts = self.config.max_attempts.min(MAX_TRACKED_ATTEMPTS as u32);
        let slot = &mut self.slots[index];

        if slot.recoveries_in_window(now, self.config.window) >= max_recoveries {
            slot.phase = SlotPhase::BudgetLockedOut {
                locked_at: now,
                cooldown,
            };
            return Some(InspectDecision::LockedOut {
                state,
                error_flag,
                status_code,
                reason: LockoutReason::FlappingBudgetExhausted,
            });
        }

        if slot.outage_attempts >= max_attempts || slot.ack_attempts_without_clear >= max_attempts {
            slot.phase = SlotPhase::BudgetLockedOut {
                locked_at: now,
                cooldown,
            };
            return Some(InspectDecision::LockedOut {
                state,
                error_flag,
                status_code,
                reason: LockoutReason::AttemptBudgetExhausted,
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
            slot.phase = SlotPhase::WaitingForOp { requested_at: now };
            return;
        }

        if slot.outage_attempts >= max_attempts {
            slot.phase = SlotPhase::BudgetLockedOut {
                locked_at: now,
                cooldown,
            };
            return;
        }

        slot.phase = SlotPhase::NeedInspectStatus {
            since: now,
            delay: step_interval,
        };
    }
}

/// Returns `true` if `config.allowed_identities` permits recovering `(vendor_id, product_id)`.
pub fn is_identity_allowed(config: &OpRecoveryConfig, vendor_id: u32, product_id: u32) -> bool {
    let Some(allowed) = config.allowed_identities else {
        return true;
    };
    allowed
        .iter()
        .any(|&(vendor, product)| vendor == vendor_id && product == product_id)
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
    NonTargetLockedOut,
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
    recoveries: [Option<Instant>; MAX_TRACKED_ATTEMPTS],
    next_recovery_slot: usize,
    inspect_failures: u32,
    code_read_failures: u32,
    ack_failures: u32,
    ack_attempts_without_clear: u32,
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
            code_read_failures: 0,
            ack_failures: 0,
            ack_attempts_without_clear: 0,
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

    fn on_observed_op(&mut self, index: usize, now: Instant) {
        match self.phase {
            SlotPhase::Idle => {}
            SlotPhase::NonTargetLockedOut => {
                self.phase = SlotPhase::Idle;
                self.inspect_failures = 0;
                self.code_read_failures = 0;
                self.ack_failures = 0;
                self.ack_attempts_without_clear = 0;
                self.dropped_at = None;
                self.last_status_code = None;
            }
            _ => self.complete_recovery(index, now),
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
        self.inspect_failures = 0;
        self.code_read_failures = 0;
        self.ack_failures = 0;
        self.ack_attempts_without_clear = 0;
        self.dropped_at = None;
        self.last_status_code = None;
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
    use super::SubdeviceIdentity;

    const EL7031_ID: SubdeviceIdentity = SubdeviceIdentity {
        vendor_id: 0x2,
        product_id: 0x1b77_3052,
    };
    const EL2004_ID: SubdeviceIdentity = SubdeviceIdentity {
        vendor_id: 0x2,
        product_id: 0x07d4_3052,
    };
    const EL70XX_ALLOWLIST: &[(u32, u32)] = &[
        (EL7031_ID.vendor_id, EL7031_ID.product_id),
        (0x2, 0x1b81_3052),
    ];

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
            allowed_identities: Some(EL70XX_ALLOWLIST),
        })
    }

    fn drive_clean_safeop_write_op(
        tracker: &mut OpRecoveryTracker,
        index: usize,
        t: Instant,
        outcome: RecoveryWriteOutcome,
    ) {
        let decision = tracker.on_inspect_status_result(index, Ok(0x0004), t);
        assert_eq!(
            decision,
            InspectDecision::NeedsOpRequest {
                raw_al_status: 0x0004,
            }
        );
        tracker.on_write_result(index, RecoveryWriteKind::OpRequest, outcome, t);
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
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::SyncManagerWatchdog), t0),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
            }
        );
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::WriteAck { index: 0 })
        );

        tracker.on_write_result(
            0,
            RecoveryWriteKind::Ack,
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

        let t2 = t1 + Duration::from_millis(20);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t2);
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
    fn non_allowlisted_status_code_and_non_safeop_emit_permanent_locked_out() {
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
            assert_eq!(
                tracker.on_inspect_code_result(0, Ok(forbidden), t0),
                InspectDecision::LockedOut {
                    state: Some(SubDeviceState::SafeOp),
                    error_flag: true,
                    status_code: Some(forbidden),
                    reason: LockoutReason::UnrecoverableAlStatusCode,
                }
            );
            assert!(tracker.is_locked_out(0));
            assert_eq!(tracker.next_action(t0), None);
            assert_eq!(
                tracker.take_event(),
                Some(RecoveryEvent::LockedOut {
                    index: 0,
                    state: Some(SubDeviceState::SafeOp),
                    error_flag: true,
                    status_code: Some(forbidden),
                    reason: LockoutReason::UnrecoverableAlStatusCode,
                })
            );
        }

        for bad_state in [0x0001u16, 0x0002u16] {
            let mut tracker = tracker_for_el70xx();
            let t0 = Instant::now();
            tracker.observe_states(&[SubDeviceState::PreOp], &[EL7031_ID], t0);
            assert!(matches!(
                tracker.on_inspect_status_result(0, Ok(bad_state), t0),
                InspectDecision::LockedOut {
                    reason: LockoutReason::NotInSafeOp,
                    ..
                }
            ));
            assert!(tracker.is_locked_out(0));
            assert_eq!(tracker.next_action(t0), None);
            assert!(matches!(
                tracker.take_event(),
                Some(RecoveryEvent::LockedOut {
                    index: 0,
                    reason: LockoutReason::NotInSafeOp,
                    ..
                })
            ));
        }
    }

    #[test]
    fn non_target_identity_locks_out_without_emitting_permanent_locked_out_or_recovered() {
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
                vendor_id: EL2004_ID.vendor_id,
                product_id: EL2004_ID.product_id,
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
    fn failed_write_ack_preserves_write_op_budget_and_emits_permanent_lockout_at_limit() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_inspect_retries: 4,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        for i in 0..3u64 {
            let t = t0 + Duration::from_millis(i * 50);
            let _ = tracker.on_inspect_status_result(0, Ok(0x0014), t);
            let _ = tracker.on_inspect_code_result(0, Ok(AlStatusCode::SyncManagerWatchdog), t);
            tracker.on_write_result(0, RecoveryWriteKind::Ack, RecoveryWriteOutcome::Failed, t);
            assert!(!tracker.is_locked_out(0));
            assert_eq!(tracker.take_event(), None);
        }

        let t_ok = t0 + Duration::from_millis(200);
        drive_clean_safeop_write_op(&mut tracker, 0, t_ok, RecoveryWriteOutcome::Succeeded);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t_ok);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 1,
                downtime: Duration::from_millis(200),
                last_status_code: Some(AlStatusCode::SyncManagerWatchdog),
            })
        );

        // Exhausting max_inspect_retries on WriteAck enters permanent lockout.
        let t_next = t_ok + Duration::from_secs(1);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_next);
        for i in 0..4u64 {
            let t = t_next + Duration::from_millis(i * 50);
            let _ = tracker.on_inspect_status_result(0, Ok(0x0014), t);
            let _ = tracker.on_inspect_code_result(0, Ok(AlStatusCode::SyncManagerWatchdog), t);
            tracker.on_write_result(0, RecoveryWriteKind::Ack, RecoveryWriteOutcome::Failed, t);
        }
        assert!(tracker.is_locked_out(0));
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 0,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
                reason: LockoutReason::AckWriteRetriesExhausted,
            })
        );
    }

    #[test]
    fn failed_write_op_consumes_budget_into_cooldown_without_permanent_lockout_event() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 2,
            max_inspect_retries: 10,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        drive_clean_safeop_write_op(&mut tracker, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(!tracker.is_locked_out(0));

        let t1 = t0 + Duration::from_millis(50);
        drive_clean_safeop_write_op(&mut tracker, 0, t1, RecoveryWriteOutcome::Failed);
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);
        assert_eq!(tracker.next_action(t1 + Duration::from_millis(50)), None);
    }

    #[test]
    fn inspect_status_self_recovery_resets_outage_attempts_records_window_and_emits_event() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 2,
            max_recoveries_in_window: 2,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();

        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        drive_clean_safeop_write_op(&mut tracker, 0, t0, RecoveryWriteOutcome::Succeeded);
        let t_retry = t0 + Duration::from_millis(1000);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_retry);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0008), t_retry),
            InspectDecision::RetryLater
        );
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 1,
                downtime: Duration::from_millis(1000),
                last_status_code: None,
            })
        );
        assert!(!tracker.has_non_idle_slots());

        // Subsequent dropout gets a full 2-attempt budget (outage_attempts was reset), while the
        // first self-recovery counted toward max_recoveries_in_window = 2.
        let t1 = t_retry + Duration::from_secs(2);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t1);
        drive_clean_safeop_write_op(&mut tracker, 0, t1, RecoveryWriteOutcome::Succeeded);
        let t1_second = t1 + Duration::from_millis(1000);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t1_second);
        drive_clean_safeop_write_op(&mut tracker, 0, t1_second, RecoveryWriteOutcome::Succeeded);
        let t1_done = t1_second + Duration::from_millis(20);
        tracker.observe_states(&[SubDeviceState::Op], &[EL7031_ID], t1_done);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                index: 0,
                outage_attempts: 2,
                downtime: Duration::from_millis(1020),
                last_status_code: None,
            })
        );

        // 3rd dropout within the 60s window trips the flapping breaker because recovery #1 was recorded.
        let t2 = t1_done + Duration::from_secs(2);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t2);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t2),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: false,
                status_code: None,
                reason: LockoutReason::FlappingBudgetExhausted,
            }
        );
        assert_eq!(tracker.take_event(), None);
    }

    #[test]
    fn inspect_read_failures_preserve_op_budget_and_emit_permanent_lockout_at_limit() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_inspect_retries: 3,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);

        assert_eq!(
            tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                error: AlReadError::WorkingCounter,
            }
        );
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(AlReadError::Timeout), t1),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2,
                error: AlReadError::Timeout,
            }
        );
        let t2 = t0 + Duration::from_millis(100);
        let _ = tracker.on_inspect_status_result(0, Ok(0x0014), t2);
        assert_eq!(
            tracker.on_inspect_code_result(0, Err(AlReadError::WorkingCounter), t2),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                error: AlReadError::WorkingCounter,
            }
        );
        assert!(!tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);

        // Status read succeeded at t2, so status read failures restart from 1 independently of code_read_failures.
        let t3 = t0 + Duration::from_millis(150);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t3),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                error: AlReadError::WorkingCounter,
            }
        );
        let t4 = t0 + Duration::from_millis(200);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t4),
            InspectDecision::RetryReadFailure {
                inspect_failures: 2,
                error: AlReadError::WorkingCounter,
            }
        );
        let t5 = t0 + Duration::from_millis(250);
        assert_eq!(
            tracker.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t5),
            InspectDecision::LockedOut {
                state: None,
                error_flag: false,
                status_code: None,
                reason: LockoutReason::InspectReadRetriesExhausted,
            }
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 0,
                state: None,
                error_flag: false,
                status_code: None,
                reason: LockoutReason::InspectReadRetriesExhausted,
            })
        );
    }

    fn assert_code_read_exhaustion(max_retries: u32) {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_inspect_retries: max_retries,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let mut t = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);

        for attempt in 1..max_retries {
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
                tracker.on_inspect_code_result(0, Err(AlReadError::WorkingCounter), t),
                InspectDecision::RetryReadFailure {
                    inspect_failures: attempt,
                    error: AlReadError::WorkingCounter,
                }
            );
            assert!(!tracker.is_locked_out(0));
            assert_eq!(tracker.take_event(), None);
            t += Duration::from_millis(50);
        }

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
            tracker.on_inspect_code_result(0, Err(AlReadError::WorkingCounter), t),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: None,
                reason: LockoutReason::StatusCodeReadRetriesExhausted,
            }
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.next_action(t + Duration::from_secs(120)), None);
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 0,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: None,
                reason: LockoutReason::StatusCodeReadRetriesExhausted,
            })
        );
    }

    #[test]
    fn code_read_failures_exhaust_into_permanent_status_code_lockout() {
        assert_code_read_exhaustion(3);
        assert_code_read_exhaustion(60);
    }

    #[test]
    fn persistent_safeop_err_with_ack_succeeded_enters_budget_cooldown_without_permanent_lockout() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 3,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let mut t = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);

        for _ in 0..3 {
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
                tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t),
                InspectDecision::NeedsAck {
                    raw_al_status: 0x0014,
                    status_code: Some(AlStatusCode::PllError),
                }
            );
            assert_eq!(
                tracker.next_action(t),
                Some(RecoveryAction::WriteAck { index: 0 })
            );
            tracker.on_write_result(
                0,
                RecoveryWriteKind::Ack,
                RecoveryWriteOutcome::Succeeded,
                t,
            );
            assert!(!tracker.is_locked_out(0));
            assert_eq!(tracker.take_event(), None);
            t += Duration::from_millis(50);
        }

        // Fourth round with ERR still set trips temporary BudgetLockedOut (NOT permanent LockedOut).
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::PllError),
                reason: LockoutReason::AttemptBudgetExhausted,
            }
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);
        assert_eq!(tracker.next_action(t + Duration::from_secs(30)), None);

        // After cooldown expires, ack_attempts_without_clear resets and normal recovery succeeds.
        let t_cool = t + Duration::from_secs(60);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_cool);
        assert!(!tracker.is_locked_out(0));
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0014), t_cool),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t_cool),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::PllError),
            }
        );

        // Single-attempt config must still allow one ACK followed by OP when ERR clears.
        let mut single = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let ts = Instant::now();
        single.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], ts);
        assert_eq!(
            single.on_inspect_status_result(0, Ok(0x0014), ts),
            InspectDecision::NeedsCode {
                raw_al_status: 0x0014,
            }
        );
        assert_eq!(
            single.on_inspect_code_result(0, Ok(AlStatusCode::SyncManagerWatchdog), ts),
            InspectDecision::NeedsAck {
                raw_al_status: 0x0014,
                status_code: Some(AlStatusCode::SyncManagerWatchdog),
            }
        );
        single.on_write_result(
            0,
            RecoveryWriteKind::Ack,
            RecoveryWriteOutcome::Succeeded,
            ts,
        );
        let ts_next = ts + Duration::from_millis(50);
        drive_clean_safeop_write_op(&mut single, 0, ts_next, RecoveryWriteOutcome::Succeeded);
        single.observe_states(
            &[SubDeviceState::Op],
            &[EL7031_ID],
            ts_next + Duration::from_millis(10),
        );
        assert!(matches!(
            single.take_event(),
            Some(RecoveryEvent::Recovered {
                outage_attempts: 1,
                ..
            })
        ));
    }

    #[test]
    fn out_of_phase_callbacks_preserve_locked_out_and_budget_phases() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(
            &[
                SubDeviceState::Init,
                SubDeviceState::SafeOp,
                SubDeviceState::SafeOp,
            ],
            &[EL7031_ID, EL2004_ID, EL7031_ID],
            t0,
        );
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0001), t0),
            InspectDecision::LockedOut {
                reason: LockoutReason::NotInSafeOp,
                ..
            }
        ));
        drive_clean_safeop_write_op(&mut tracker, 2, t0, RecoveryWriteOutcome::Failed);
        while tracker.take_event().is_some() {}
        assert!(tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));
        assert!(tracker.is_locked_out(2));

        for idx in [0usize, 1usize, 2usize] {
            assert_eq!(
                tracker.on_inspect_status_result(idx, Ok(0x0004), t0),
                InspectDecision::RetryLater
            );
            assert_eq!(
                tracker.on_inspect_status_result(idx, Ok(0x0008), t0),
                InspectDecision::RetryLater
            );
            assert_eq!(
                tracker.on_inspect_code_result(idx, Ok(AlStatusCode::SyncManagerWatchdog), t0),
                InspectDecision::RetryLater
            );
            tracker.on_write_result(
                idx,
                RecoveryWriteKind::Ack,
                RecoveryWriteOutcome::Succeeded,
                t0,
            );
            tracker.on_write_result(
                idx,
                RecoveryWriteKind::OpRequest,
                RecoveryWriteOutcome::Succeeded,
                t0,
            );
            assert!(tracker.is_locked_out(idx));
        }
        assert_eq!(tracker.next_action(t0), None);
        assert_eq!(tracker.take_event(), None);
    }

    #[test]
    fn extreme_duration_max_config_never_panics() {
        let cfg = OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_recoveries_in_window: 1,
            max_inspect_retries: 2,
            window: Duration::MAX,
            step_interval: Duration::MAX,
            op_confirm_timeout: Duration::MAX,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        };
        assert_eq!(cfg.recovery_budget(Duration::MAX), Duration::MAX);

        let t0 = Instant::now();
        let mut read_err_tracker = OpRecoveryTracker::new(cfg);
        read_err_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert_eq!(
            read_err_tracker.on_inspect_status_result(0, Err(AlReadError::Timeout), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                error: AlReadError::Timeout,
            }
        );
        assert_eq!(read_err_tracker.next_action(t0), None);

        let mut code_err_tracker = OpRecoveryTracker::new(cfg);
        code_err_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        let _ = code_err_tracker.on_inspect_status_result(0, Ok(0x0014), t0);
        assert_eq!(
            code_err_tracker.on_inspect_code_result(0, Err(AlReadError::WorkingCounter), t0),
            InspectDecision::RetryReadFailure {
                inspect_failures: 1,
                error: AlReadError::WorkingCounter,
            }
        );
        assert_eq!(code_err_tracker.next_action(t0), None);

        let mut budget_tracker = OpRecoveryTracker::new(cfg);
        budget_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        drive_clean_safeop_write_op(&mut budget_tracker, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(budget_tracker.is_locked_out(0));
        budget_tracker.observe_states(
            &[SubDeviceState::SafeOp],
            &[EL7031_ID],
            t0 + Duration::from_secs(60),
        );
        assert!(budget_tracker.is_locked_out(0));

        let mut flap_tracker = OpRecoveryTracker::new(cfg);
        flap_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        drive_clean_safeop_write_op(&mut flap_tracker, 0, t0, RecoveryWriteOutcome::Succeeded);
        flap_tracker.observe_states(
            &[SubDeviceState::Op],
            &[EL7031_ID],
            t0 + Duration::from_millis(10),
        );
        let t_second = t0 + Duration::from_secs(1);
        flap_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_second);
        assert_eq!(
            flap_tracker.on_inspect_status_result(0, Ok(0x0004), t_second),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: false,
                status_code: None,
                reason: LockoutReason::FlappingBudgetExhausted,
            }
        );
        assert!(flap_tracker.is_locked_out(0));

        let mut ack_tracker = OpRecoveryTracker::new(cfg);
        ack_tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        let _ = ack_tracker.on_inspect_status_result(0, Ok(0x0014), t0);
        let _ = ack_tracker.on_inspect_code_result(0, Ok(AlStatusCode::PllError), t0);
        ack_tracker.on_write_result(
            0,
            RecoveryWriteKind::Ack,
            RecoveryWriteOutcome::Succeeded,
            t0,
        );
        assert_eq!(ack_tracker.next_action(t0), None);
    }

    #[test]
    fn recovered_clears_attempt_budget_for_subsequent_dropout() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        for i in 0..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t);
            drive_clean_safeop_write_op(&mut tracker, 0, t, RecoveryWriteOutcome::Succeeded);
        }
        tracker.observe_states(
            &[SubDeviceState::Op],
            &[EL7031_ID],
            t0 + Duration::from_secs(5),
        );
        assert!(matches!(
            tracker.take_event(),
            Some(RecoveryEvent::Recovered {
                outage_attempts: 3,
                ..
            })
        ));

        let t2 = t0 + Duration::from_secs(7);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t2);
        assert!(matches!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t2),
            InspectDecision::NeedsOpRequest { .. }
        ));
        assert!(!tracker.is_locked_out(0));
    }

    #[test]
    fn budget_lockout_cools_down_while_fatal_al_stays_permanent_and_emits_locked_out() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();
        let two_safeop = [SubDeviceState::SafeOp, SubDeviceState::SafeOp];
        let two_ids = [EL7031_ID, EL7031_ID];

        tracker.observe_states(&two_safeop, &two_ids, t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );
        let _ = tracker.on_inspect_status_result(0, Ok(0x0004), t0);
        assert_eq!(
            tracker.next_action(t0),
            Some(RecoveryAction::InspectStatus { index: 1 })
        );

        // Complete attempt #1 from the NeedOpRequest entered above, then attempts #2 and #3.
        tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Succeeded,
            t0,
        );
        for i in 1..3u64 {
            let t = t0 + Duration::from_secs(i * 2);
            tracker.observe_states(&two_safeop, &two_ids, t);
            drive_clean_safeop_write_op(&mut tracker, 0, t, RecoveryWriteOutcome::Succeeded);
        }
        let t_lock = t0 + Duration::from_secs(6);
        tracker.observe_states(&two_safeop, &two_ids, t_lock);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_lock),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: false,
                status_code: None,
                reason: LockoutReason::AttemptBudgetExhausted,
            }
        );
        // Temporary budget lockout must NOT emit RecoveryEvent::LockedOut.
        assert_eq!(tracker.take_event(), None);

        let _ = tracker.on_inspect_status_result(1, Ok(0x0014), t_lock);
        assert_eq!(
            tracker.on_inspect_code_result(1, Ok(AlStatusCode::FatalSyncError), t_lock),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::FatalSyncError),
                reason: LockoutReason::UnrecoverableAlStatusCode,
            }
        );
        assert_eq!(
            tracker.take_event(),
            Some(RecoveryEvent::LockedOut {
                index: 1,
                state: Some(SubDeviceState::SafeOp),
                error_flag: true,
                status_code: Some(AlStatusCode::FatalSyncError),
                reason: LockoutReason::UnrecoverableAlStatusCode,
            })
        );
        assert!(!tracker.has_active_work());
        assert!(tracker.has_non_idle_slots());

        tracker.observe_states(&two_safeop, &two_ids, t_lock + Duration::from_secs(30));
        assert!(tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));

        let t_cool = t_lock + Duration::from_secs(61);
        tracker.observe_states(&two_safeop, &two_ids, t_cool);
        assert!(!tracker.is_locked_out(0));
        assert!(tracker.is_locked_out(1));
        assert_eq!(
            tracker.next_action(t_cool),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );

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
    fn zero_window_config_guards_budget_cooldown_against_infinite_spin() {
        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            window: Duration::ZERO,
            step_interval: Duration::from_millis(50),
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        let t0 = Instant::now();
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        drive_clean_safeop_write_op(&mut tracker, 0, t0, RecoveryWriteOutcome::Failed);
        assert!(tracker.is_locked_out(0));

        // Must stay locked out at t0 and t0 + 49ms instead of spinning immediately.
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.next_action(t0), None);

        let t_mid = t0 + Duration::from_millis(49);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_mid);
        assert!(tracker.is_locked_out(0));

        let t_after = t0 + Duration::from_millis(50);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_after);
        assert!(!tracker.is_locked_out(0));
        assert_eq!(
            tracker.next_action(t_after),
            Some(RecoveryAction::InspectStatus { index: 0 })
        );

        // Even with both window == 0 and step_interval == 0, minimum 1 ms guard prevents spin.
        let mut zero_both = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            window: Duration::ZERO,
            step_interval: Duration::ZERO,
            allowed_identities: Some(EL70XX_ALLOWLIST),
            ..OpRecoveryConfig::default()
        });
        zero_both.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        drive_clean_safeop_write_op(&mut zero_both, 0, t0, RecoveryWriteOutcome::Failed);
        zero_both.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t0);
        assert!(zero_both.is_locked_out(0));
        zero_both.observe_states(
            &[SubDeviceState::SafeOp],
            &[EL7031_ID],
            t0 + Duration::from_millis(1),
        );
        assert!(!zero_both.is_locked_out(0));
    }

    #[test]
    fn flapping_terminal_locks_out_after_max_recoveries_in_window() {
        let mut tracker = tracker_for_el70xx();
        let t0 = Instant::now();

        for i in 0..3u64 {
            let t_drop = t0 + Duration::from_secs(i * 5);
            tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_drop);
            drive_clean_safeop_write_op(&mut tracker, 0, t_drop, RecoveryWriteOutcome::Succeeded);
            tracker.observe_states(
                &[SubDeviceState::Op],
                &[EL7031_ID],
                t_drop + Duration::from_millis(20),
            );
            assert!(matches!(
                tracker.take_event(),
                Some(RecoveryEvent::Recovered {
                    outage_attempts: 1,
                    ..
                })
            ));
        }

        let t_flap = t0 + Duration::from_secs(15);
        tracker.observe_states(&[SubDeviceState::SafeOp], &[EL7031_ID], t_flap);
        assert_eq!(
            tracker.on_inspect_status_result(0, Ok(0x0004), t_flap),
            InspectDecision::LockedOut {
                state: Some(SubDeviceState::SafeOp),
                error_flag: false,
                status_code: None,
                reason: LockoutReason::FlappingBudgetExhausted,
            }
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(tracker.take_event(), None);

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
