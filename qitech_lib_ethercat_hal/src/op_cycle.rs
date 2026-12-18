use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use std::time::Instant;

use ethercrab::AlStatusCode;
use ethercrab::Command;
use ethercrab::MainDevice;
use ethercrab::RegisterAddress;
use ethercrab::SubDeviceState;
use ethercrab::error::Error;
use ethercrab::error::PduError;

use crate::op_recovery::AL_CONTROL_OP;
use crate::op_recovery::AL_CONTROL_SAFEOP_ACK;
use crate::op_recovery::AlReadError;
use crate::op_recovery::InspectDecision;
use crate::op_recovery::LockoutReason;
use crate::op_recovery::OpRecoveryTracker;
use crate::op_recovery::RecoveryAction;
use crate::op_recovery::RecoveryEvent;
use crate::op_recovery::RecoveryWriteKind;
use crate::op_recovery::RecoveryWriteOutcome;

pub(crate) const OP_MASK_STALE_THRESHOLD: Duration = Duration::from_millis(100);
pub(crate) const PDU_RETRY_COUNT: usize = 2;

/// Configuration bounds for [`OpFailureTracker`] and [`should_abort_op_cycle`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpFailureLimits {
    pub(crate) required_stable_cycles: u32,
    pub(crate) max_consecutive_failures: u32,
    pub(crate) max_failure_duration: Option<Duration>,
    pub(crate) op_mask_stale_threshold: Duration,
}

/// Summary returned when cyclic `tx_rx_dc` recovers from a consecutive failure streak.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutageRecovery {
    pub(crate) failed_cycles: u32,
    pub(crate) outage_ms: u64,
}

/// Outcome of recording a single failed cyclic `tx_rx_dc` exchange in OP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpFailureOutcome {
    pub(crate) consecutive_failures: u32,
    pub(crate) failure_duration: Duration,
    pub(crate) fatal: bool,
    pub(crate) mark_op_mask_stale: bool,
}

/// Snapshot of subdevice states observed during an OP cycle.
pub(crate) struct OpStateSnapshot<'a> {
    pub(crate) states: &'a [SubDeviceState],
    pub(crate) addresses: &'a [u16],
    pub(crate) all_op: bool,
    pub(crate) now: Instant,
}

/// Shared atomics publishing live bus-wide and per-subdevice OP status.
pub(crate) struct OpStateAtomics<'a> {
    pub(crate) all_operational: &'a AtomicBool,
    pub(crate) op_mask: &'a AtomicU32,
}

/// Details of a subdevice that entered permanent OP recovery lockout and requires bus re-init.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PermanentSubdeviceLockout {
    pub(crate) index: usize,
    pub(crate) device_address: Option<u16>,
    pub(crate) state: Option<SubDeviceState>,
    pub(crate) error_flag: bool,
    pub(crate) status_code: Option<AlStatusCode>,
    pub(crate) reason: LockoutReason,
}

/// Tracks cyclic `tx_rx_dc` failure streaks, wall-clock abort limits, and post-outage stability.
pub(crate) struct OpFailureTracker {
    consecutive_failures: u32,
    first_failure_at: Option<Instant>,
    stable_tx_rx_cycles: u32,
    limits: OpFailureLimits,
}

impl OpFailureTracker {
    pub(crate) fn new(limits: OpFailureLimits) -> Self {
        Self {
            consecutive_failures: 0,
            first_failure_at: None,
            stable_tx_rx_cycles: limits.required_stable_cycles,
            limits,
        }
    }

    /// Records a successful cyclic exchange. Returns [`OutageRecovery`] when recovering from a
    /// failure streak, measured from the `cycle_start` of failure #1 until `now`.
    pub(crate) fn record_success(&mut self, now: Instant) -> Option<OutageRecovery> {
        self.stable_tx_rx_cycles = self.stable_tx_rx_cycles.saturating_add(1);
        if self.consecutive_failures == 0 {
            return None;
        }
        let failed_cycles = self.consecutive_failures;
        let outage_ms = self.first_failure_at.take().map_or(0, |started| {
            now.saturating_duration_since(started).as_millis() as u64
        });
        self.consecutive_failures = 0;
        Some(OutageRecovery {
            failed_cycles,
            outage_ms,
        })
    }

    /// Records a failed cyclic exchange that began at `cycle_start` and returned at `now`.
    /// Anchoring `first_failure_at` to `cycle_start` includes failure #1's actual elapsed stall.
    pub(crate) fn record_failure(
        &mut self,
        cycle_start: Instant,
        now: Instant,
        error: &Error,
    ) -> OpFailureOutcome {
        if self.consecutive_failures == 0 {
            self.first_failure_at = Some(cycle_start);
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let failure_duration = self.first_failure_at.map_or(Duration::ZERO, |started| {
            now.saturating_duration_since(started)
        });
        self.stable_tx_rx_cycles = 0;
        let fatal = should_abort_op_cycle(
            error,
            self.consecutive_failures,
            failure_duration,
            &self.limits,
        );
        OpFailureOutcome {
            consecutive_failures: self.consecutive_failures,
            failure_duration,
            fatal,
            mark_op_mask_stale: failure_duration >= self.limits.op_mask_stale_threshold,
        }
    }

    pub(crate) fn is_stable_for_recovery(&self) -> bool {
        self.stable_tx_rx_cycles >= self.limits.required_stable_cycles
    }

    pub(crate) fn reset_stable_cycles(&mut self) {
        self.stable_tx_rx_cycles = 0;
    }
}

/// Publishes per-subdevice OP status atomics and logs transitions out of / back into full OP.
#[derive(Default)]
pub(crate) struct SubdeviceOpState {
    op_drop_logged: bool,
    op_lost_since: Option<Instant>,
}

impl SubdeviceOpState {
    pub(crate) fn mark_stale(all_op: &AtomicBool, op_mask: &AtomicU32) {
        op_mask.store(0, Relaxed);
        all_op.store(false, Relaxed);
    }

    pub(crate) fn observe_and_publish(
        &mut self,
        snapshot: &OpStateSnapshot<'_>,
        atomics: &OpStateAtomics<'_>,
    ) -> bool {
        let op_mask = compute_subdevice_op_mask(snapshot.states, snapshot.addresses);
        atomics.all_operational.store(snapshot.all_op, Relaxed);
        atomics.op_mask.store(op_mask, Relaxed);

        if !snapshot.all_op && !self.op_drop_logged {
            self.op_drop_logged = true;
            self.op_lost_since = Some(snapshot.now);
            tracing::error!(
                states = ?snapshot.states,
                "one or more EtherCAT subdevices left OP during cyclic exchange"
            );
        } else if snapshot.all_op {
            self.op_drop_logged = false;
            if let Some(since) = self.op_lost_since.take() {
                tracing::debug!(
                    not_all_op_ms =
                        snapshot.now.saturating_duration_since(since).as_millis() as u64,
                    "all EtherCAT subdevices back in OP"
                );
            }
        }
        snapshot.all_op
    }
}

/// Drains pending recovery events and returns the first permanent subdevice lockout, if any.
pub(crate) fn drain_recovery_events(
    tracker: &mut OpRecoveryTracker,
    subdevice_addresses: &[u16],
    is_startup_ramp: bool,
) -> Option<PermanentSubdeviceLockout> {
    let mut permanent_lockout = None;
    while let Some(event) = tracker.take_event() {
        if let Some(lockout) = log_recovery_event(event, subdevice_addresses, is_startup_ramp)
            && permanent_lockout.is_none()
        {
            permanent_lockout = Some(lockout);
        }
    }
    permanent_lockout
}

/// Runs at most one recovery PDU exchange. Returns `false` if the PDU exchange itself failed
/// so the caller can back off subsequent recovery traffic until cyclic frames stabilize again.
pub(crate) async fn service_op_recovery(
    tracker: &mut OpRecoveryTracker,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    now: Instant,
) -> bool {
    let Some(action) = tracker.next_action(now) else {
        return true;
    };

    match action {
        RecoveryAction::InspectStatus { index } => {
            service_inspect_status(tracker, maindevice, subdevice_addresses, index).await
        }
        RecoveryAction::InspectCode { index } => {
            service_inspect_code(tracker, maindevice, subdevice_addresses, index).await
        }
        RecoveryAction::WriteAck { index } => {
            service_write_al_control(
                tracker,
                maindevice,
                subdevice_addresses,
                index,
                RecoveryWriteKind::Ack,
            )
            .await
        }
        RecoveryAction::WriteOp { index } => {
            service_write_al_control(
                tracker,
                maindevice,
                subdevice_addresses,
                index,
                RecoveryWriteKind::OpRequest,
            )
            .await
        }
    }
}

fn should_abort_op_cycle(
    error: &Error,
    consecutive_failures: u32,
    failure_duration: Duration,
    limits: &OpFailureLimits,
) -> bool {
    if !is_retryable(error) {
        return true;
    }
    if consecutive_failures > limits.max_consecutive_failures {
        return true;
    }
    if let Some(max_duration) = limits.max_failure_duration
        && failure_duration >= max_duration
    {
        return true;
    }
    false
}

/// Whether a failed `tx_rx_dc` may succeed on the next cycle. Errors `tx_rx_dc` can't
/// return (state transitions, SDO, EEPROM, WKC) are fatal so they don't go unnoticed if
/// that changes.
pub(crate) fn is_retryable(error: &Error) -> bool {
    match error {
        // Lost, late or garbled reply
        Error::Timeout(_) | Error::Wire(_) => true,
        Error::Pdu(PduError::Decode | PduError::InvalidIndex(_) | PduError::Validation(_)) => true,
        // No free frame slot. Either briefly, or because the TX/RX thread stopped, which
        // handle_op checks separately.
        Error::Pdu(PduError::InvalidFrameState | PduError::SwapState) => true,
        // The PDI doesn't fit a frame, which recurs every cycle
        Error::Pdu(PduError::TooLong | PduError::CreateFrame | PduError::Ethernet) => false,
        // SendFrame, ReceiveFrame and PartialSend end the TX/RX task instead of reaching
        // tx_rx_dc, so they show up as the TX/RX thread exiting
        _ => false,
    }
}

pub(crate) fn compute_subdevice_op_mask(states: &[SubDeviceState], addresses: &[u16]) -> u32 {
    let mut mask = 0u32;
    for (&state, &addr) in states.iter().zip(addresses.iter()) {
        if state == SubDeviceState::Op
            && let Some(bit) = crate::subdevice_op_bit(addr)
        {
            mask |= bit;
        }
    }
    mask
}

/// Estimates how many internal PDU retries `tx_rx_dc` needed before succeeding, capped to
/// `RetryBehaviour::Count(PDU_RETRY_COUNT)`. Returns `0` for normal cycles below `pdu_timeout`.
pub(crate) fn compute_rescued_retries(elapsed: Duration, pdu_timeout: Duration) -> u32 {
    let timeout_ns = pdu_timeout.as_nanos();
    if timeout_ns == 0 {
        return 0;
    }
    let elapsed_ns = elapsed.as_nanos();
    if elapsed_ns < timeout_ns {
        return 0;
    }
    (elapsed_ns / timeout_ns).min(PDU_RETRY_COUNT as u128) as u32
}

/// Reads `/sys/class/net/<iface>/carrier` into a stack buffer with zero heap allocation.
/// Returns `true` when the kernel reports carrier `0`, `EINVAL` (interface administratively down),
/// or `ENODEV`/`ENOENT`/`ENXIO` (unplugged USB-Ethernet adapter removed from sysfs).
pub(crate) fn read_carrier_down(path: &Path) -> bool {
    let mut buf = [0u8; 8];
    std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut buf))
        .map(|n| parse_carrier_down(&buf[..n]).unwrap_or(false))
        .unwrap_or_else(|err| is_carrier_down_os_error(&err))
}

fn parse_carrier_down(bytes: &[u8]) -> Option<bool> {
    let byte = bytes.iter().copied().find(|b| !b.is_ascii_whitespace())?;
    match byte {
        b'0' => Some(true),
        b'1' => Some(false),
        _ => None,
    }
}

fn is_carrier_down_os_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL | libc::ENODEV | libc::ENOENT | libc::ENXIO)
    )
}

fn classify_al_read_error(error: &Error) -> AlReadError {
    match error {
        Error::WorkingCounter { .. } => AlReadError::WorkingCounter,
        Error::Timeout(_) => AlReadError::Timeout,
        _ => AlReadError::Transport,
    }
}

async fn service_inspect_status(
    tracker: &mut OpRecoveryTracker,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    index: usize,
) -> bool {
    let Some(&addr) = subdevice_addresses.get(index) else {
        return true;
    };
    let raw_res = Command::fprd(addr, RegisterAddress::AlStatus.into())
        .receive::<u16>(maindevice)
        .await;
    let status_res = raw_res.map_err(|err| {
        tracing::debug!(
            device_address = format_args!("{addr:#06x}"),
            %err,
            "AL status register read failed during OP recovery"
        );
        classify_al_read_error(&err)
    });
    let io_ok = status_res.is_ok();
    let decision = tracker.on_inspect_status_result(index, status_res, Instant::now());
    log_inspect_decision(addr, decision);
    io_ok
}

async fn service_inspect_code(
    tracker: &mut OpRecoveryTracker,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    index: usize,
) -> bool {
    let Some(&addr) = subdevice_addresses.get(index) else {
        return true;
    };
    let raw_res = Command::fprd(addr, RegisterAddress::AlStatusCode.into())
        .receive::<AlStatusCode>(maindevice)
        .await;
    let code_res = raw_res.map_err(|err| {
        tracing::debug!(
            device_address = format_args!("{addr:#06x}"),
            %err,
            "AL status code register read failed during OP recovery"
        );
        classify_al_read_error(&err)
    });
    let io_ok = code_res.is_ok();
    let decision = tracker.on_inspect_code_result(index, code_res, Instant::now());
    log_inspect_decision(addr, decision);
    io_ok
}

struct AlControlWriteSpec {
    control_word: u16,
    ok_msg: &'static str,
    err_msg: &'static str,
}

async fn service_write_al_control(
    tracker: &mut OpRecoveryTracker,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    index: usize,
    kind: RecoveryWriteKind,
) -> bool {
    let Some(&addr) = subdevice_addresses.get(index) else {
        return true;
    };
    let spec = match kind {
        RecoveryWriteKind::Ack => AlControlWriteSpec {
            control_word: AL_CONTROL_SAFEOP_ACK,
            ok_msg: "acknowledged SafeOp error in AL Control",
            err_msg: "failed to acknowledge SafeOp error in AL Control",
        },
        RecoveryWriteKind::OpRequest => AlControlWriteSpec {
            control_word: AL_CONTROL_OP,
            ok_msg: "requested OP transition in AL Control",
            err_msg: "failed to request OP transition in AL Control",
        },
    };
    let res = Command::fpwr(addr, RegisterAddress::AlControl.into())
        .send_receive::<u16>(maindevice, spec.control_word)
        .await;
    let outcome = res
        .inspect(|_| {
            tracing::debug!(
                device_address = format_args!("{addr:#06x}"),
                "{}",
                spec.ok_msg
            );
        })
        .inspect_err(|err| {
            tracing::warn!(
                device_address = format_args!("{addr:#06x}"),
                %err,
                "{}",
                spec.err_msg
            );
        })
        .map_or(RecoveryWriteOutcome::Failed, |_| {
            RecoveryWriteOutcome::Succeeded
        });
    tracker.on_write_result(index, kind, outcome, Instant::now());
    outcome == RecoveryWriteOutcome::Succeeded
}

fn log_recovery_event(
    event: RecoveryEvent,
    subdevice_addresses: &[u16],
    is_startup_ramp: bool,
) -> Option<PermanentSubdeviceLockout> {
    match event {
        RecoveryEvent::Recovered {
            index,
            outage_attempts,
            downtime,
            last_status_code,
        } => {
            let addr = subdevice_addresses.get(index).copied().unwrap_or(0);
            tracing::debug!(
                device_address = format_args!("{addr:#06x}"),
                outage_attempts,
                downtime_ms = downtime.as_millis() as u64,
                ?last_status_code,
                "{}",
                if is_startup_ramp {
                    "subdevice recovered to OP during startup ramp"
                } else {
                    "subdevice recovered to OP"
                }
            );
            None
        }
        RecoveryEvent::LockedOut {
            index,
            state,
            error_flag,
            status_code,
            reason,
        } => {
            let device_address = subdevice_addresses.get(index).copied();
            tracing::error!(
                index,
                device_address = format_args!("{:#06x}", device_address.unwrap_or(0)),
                ?state,
                error_flag,
                ?status_code,
                %reason,
                "subdevice entered permanent OP recovery lockout; aborting OP loop"
            );
            Some(PermanentSubdeviceLockout {
                index,
                device_address,
                state,
                error_flag,
                status_code,
                reason,
            })
        }
    }
}

fn log_inspect_decision(addr: u16, decision: InspectDecision) {
    match decision {
        InspectDecision::NeedsCode { .. } | InspectDecision::RetryLater => {}
        InspectDecision::NeedsAck {
            raw_al_status,
            status_code,
        } => {
            tracing::warn!(
                device_address = format_args!("{addr:#06x}"),
                raw_al_status = format_args!("{raw_al_status:#06x}"),
                ?status_code,
                "subdevice left OP with error flag; acknowledging AL error"
            );
        }
        InspectDecision::NeedsOpRequest { raw_al_status } => {
            tracing::debug!(
                device_address = format_args!("{addr:#06x}"),
                raw_al_status = format_args!("{raw_al_status:#06x}"),
                "subdevice in SafeOp without error flag; requesting OP"
            );
        }
        InspectDecision::LockedOut {
            state,
            error_flag,
            status_code,
            reason,
        } => {
            tracing::error!(
                device_address = format_args!("{addr:#06x}"),
                ?state,
                error_flag,
                ?status_code,
                %reason,
                "locking out OP recovery for subdevice"
            );
        }
        InspectDecision::RetryReadFailure {
            inspect_failures,
            error,
        } => {
            if inspect_failures == 1 || inspect_failures % 10 == 0 {
                tracing::warn!(
                    device_address = format_args!("{addr:#06x}"),
                    inspect_failures,
                    %error,
                    "transient AL register read failure during OP recovery inspect; retrying"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;
    use std::time::Instant;

    use ethercrab::SubDeviceState;
    use ethercrab::error::Error;
    use ethercrab::error::TimeoutError;

    use super::OP_MASK_STALE_THRESHOLD;
    use super::OpFailureLimits;
    use super::OpFailureTracker;
    use super::OutageRecovery;
    use super::PermanentSubdeviceLockout;
    use super::compute_subdevice_op_mask;
    use super::drain_recovery_events;
    use super::is_carrier_down_os_error;
    use super::parse_carrier_down;
    use super::read_carrier_down;
    use super::should_abort_op_cycle;
    use crate::op_recovery::AlReadError;
    use crate::op_recovery::LockoutReason;
    use crate::op_recovery::OpRecoveryConfig;
    use crate::op_recovery::OpRecoveryTracker;
    use crate::op_recovery::RecoveryWriteKind;
    use crate::op_recovery::RecoveryWriteOutcome;

    fn test_limits(
        required_stable_cycles: u32,
        max_consecutive_failures: u32,
        max_failure_duration: Option<Duration>,
        op_mask_stale_threshold: Duration,
    ) -> OpFailureLimits {
        OpFailureLimits {
            required_stable_cycles,
            max_consecutive_failures,
            max_failure_duration,
            op_mask_stale_threshold,
        }
    }

    #[test]
    fn should_abort_op_cycle_respects_retryability_count_and_wall_clock_duration() {
        let timeout_err = Error::Timeout(TimeoutError::Pdu);
        let limits = test_limits(
            50,
            3000,
            Some(Duration::from_secs(3)),
            OP_MASK_STALE_THRESHOLD,
        );

        assert!(!should_abort_op_cycle(
            &timeout_err,
            250,
            Duration::from_millis(2999),
            &limits
        ));
        assert!(should_abort_op_cycle(
            &timeout_err,
            250,
            Duration::from_millis(3000),
            &limits
        ));
        assert!(should_abort_op_cycle(
            &timeout_err,
            3001,
            Duration::from_millis(500),
            &limits
        ));
        assert!(should_abort_op_cycle(
            &Error::StateTransition,
            1,
            Duration::from_millis(1),
            &limits
        ));
        assert!(should_abort_op_cycle(
            &Error::SendFrame,
            1,
            Duration::from_millis(1),
            &limits
        ));
        assert!(should_abort_op_cycle(
            &Error::WorkingCounter {
                expected: 1,
                received: 0,
            },
            1,
            Duration::from_millis(1),
            &limits
        ));

        let no_cap = test_limits(50, 5, None, OP_MASK_STALE_THRESHOLD);
        assert!(!should_abort_op_cycle(
            &timeout_err,
            5,
            Duration::from_secs(10),
            &no_cap
        ));
    }

    #[test]
    fn op_failure_tracker_tracks_outage_stability_and_stale_threshold() {
        let t0 = Instant::now();
        let timeout = Error::Timeout(TimeoutError::Pdu);
        let mut tracker = OpFailureTracker::new(test_limits(
            3,
            100,
            Some(Duration::from_secs(5)),
            OP_MASK_STALE_THRESHOLD,
        ));

        assert!(tracker.is_stable_for_recovery());
        let first = tracker.record_failure(t0, t0 + Duration::from_millis(75), &timeout);
        assert!(!first.fatal && !first.mark_op_mask_stale);
        assert_eq!(first.failure_duration, Duration::from_millis(75));
        assert!(!tracker.is_stable_for_recovery());

        let second = tracker.record_failure(
            t0 + Duration::from_millis(75),
            t0 + Duration::from_millis(150),
            &timeout,
        );
        assert!(!second.fatal && second.mark_op_mask_stale);
        assert_eq!(second.failure_duration, Duration::from_millis(150));

        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(151)),
            Some(OutageRecovery {
                failed_cycles: 2,
                outage_ms: 151,
            })
        );
        assert!(!tracker.is_stable_for_recovery());
        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(152)),
            None
        );
        assert!(!tracker.is_stable_for_recovery());
        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(153)),
            None
        );
        assert!(tracker.is_stable_for_recovery());

        // Raised watchdog delays stale marking; shorter watchdogs (e.g. 50 ms) are NOT clamped up to 100 ms.
        let mut raised = OpFailureTracker::new(test_limits(
            3,
            100,
            Some(Duration::from_secs(5)),
            Duration::from_millis(400),
        ));
        assert!(
            !raised
                .record_failure(t0, t0 + Duration::from_millis(399), &timeout)
                .mark_op_mask_stale
        );
        assert!(
            raised
                .record_failure(
                    t0 + Duration::from_millis(399),
                    t0 + Duration::from_millis(400),
                    &timeout,
                )
                .mark_op_mask_stale
        );

        let mut shorter = OpFailureTracker::new(test_limits(
            3,
            100,
            Some(Duration::from_secs(5)),
            Duration::from_millis(50),
        ));
        assert!(
            !shorter
                .record_failure(t0, t0 + Duration::from_millis(49), &timeout)
                .mark_op_mask_stale
        );
        assert!(
            shorter
                .record_failure(
                    t0 + Duration::from_millis(49),
                    t0 + Duration::from_millis(50),
                    &timeout,
                )
                .mark_op_mask_stale
        );
    }

    #[test]
    fn drain_recovery_events_triggers_abort_only_on_permanent_lockout_not_budget_cooldown() {
        let addrs = [0x1001u16, 0x1002u16];
        let t0 = Instant::now();

        let mut tracker = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_attempts: 1,
            max_inspect_retries: 2,
            ..OpRecoveryConfig::default()
        });
        tracker.observe_states(&[SubDeviceState::SafeOp, SubDeviceState::Op], t0);
        _ = tracker.on_inspect_status_result(0, Ok(0x0004), t0);
        tracker.on_write_result(
            0,
            RecoveryWriteKind::OpRequest,
            RecoveryWriteOutcome::Failed,
            t0,
        );
        assert!(tracker.is_locked_out(0));
        assert_eq!(drain_recovery_events(&mut tracker, &addrs, false), None);

        let t1 = t0 + Duration::from_millis(50);
        tracker.observe_states(&[SubDeviceState::SafeOp, SubDeviceState::Init], t1);
        _ = tracker.on_inspect_status_result(1, Ok(0x0001), t1);
        assert_eq!(
            drain_recovery_events(&mut tracker, &addrs, false),
            Some(PermanentSubdeviceLockout {
                index: 1,
                device_address: Some(0x1002),
                state: Some(SubDeviceState::Init),
                error_flag: false,
                status_code: None,
                reason: LockoutReason::NotInSafeOp,
            })
        );

        let mut unreachable = OpRecoveryTracker::new(OpRecoveryConfig {
            enabled: true,
            max_inspect_retries: 1,
            ..OpRecoveryConfig::default()
        });
        unreachable.observe_states(&[SubDeviceState::None], t0);
        _ = unreachable.on_inspect_status_result(0, Err(AlReadError::WorkingCounter), t0);
        assert_eq!(
            drain_recovery_events(&mut unreachable, &[], false),
            Some(PermanentSubdeviceLockout {
                index: 0,
                device_address: None,
                state: None,
                error_flag: false,
                status_code: None,
                reason: LockoutReason::InspectReadRetriesExhausted,
            })
        );
    }

    #[test]
    fn carrier_parsing_and_file_read_detect_link_down_up_and_usb_nic_unplug() {
        assert_eq!(parse_carrier_down(b"0\n"), Some(true));
        assert_eq!(parse_carrier_down(b" 0 \r\n"), Some(true));
        assert_eq!(parse_carrier_down(b"1\n"), Some(false));
        assert_eq!(parse_carrier_down(b""), None);
        assert_eq!(parse_carrier_down(b"x\n"), None);

        for errno in [libc::EINVAL, libc::ENODEV, libc::ENOENT, libc::ENXIO] {
            assert!(is_carrier_down_os_error(
                &std::io::Error::from_raw_os_error(errno)
            ));
        }
        assert!(!is_carrier_down_os_error(
            &std::io::Error::from_raw_os_error(libc::EACCES)
        ));

        let dir = std::env::temp_dir().join(format!("qitech-carrier-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for (name, content, expected) in [
            ("carrier_down", b"0\n", true),
            ("carrier_up", b"1\n", false),
            ("carrier_bad", b"x\n", false),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, content).expect("write fixture");
            assert_eq!(read_carrier_down(&path), expected);
        }
        assert!(read_carrier_down(Path::new("/nonexistent/carrier/file")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_subdevice_op_mask_tracks_station_addresses_and_ignores_out_of_range() {
        assert_eq!(crate::subdevice_op_bit(0x0fff), None);
        assert_eq!(crate::subdevice_op_bit(0x1000), Some(1 << 0));
        assert_eq!(crate::subdevice_op_bit(0x1020), None);

        let states = [
            SubDeviceState::Op,
            SubDeviceState::Op,
            SubDeviceState::SafeOp,
            SubDeviceState::Op,
            SubDeviceState::Op,
        ];
        let addrs = [0x1000, 0x1001, 0x1003, 0x1004, 0x2000];
        let mask = compute_subdevice_op_mask(&states, &addrs);
        assert_eq!(mask, (1 << 0) | (1 << 1) | (1 << 4));
        assert!(!crate::is_subdevice_operational_in_mask(mask, 0x1003));
        assert!(crate::is_subdevice_operational_in_mask(mask, 0x1004));
        assert!(!crate::is_subdevice_operational_in_mask(mask, 0x2000));
    }

    #[test]
    fn compute_rescued_retries_handles_boundaries_clamp_and_zero_timeout() {
        let t = Duration::from_millis(25);
        assert_eq!(
            super::compute_rescued_retries(Duration::from_millis(24), t),
            0
        );
        assert_eq!(
            super::compute_rescued_retries(Duration::from_millis(25), t),
            1
        );
        assert_eq!(
            super::compute_rescued_retries(Duration::from_millis(50), t),
            2
        );
        assert_eq!(
            super::compute_rescued_retries(Duration::from_millis(500), t),
            super::PDU_RETRY_COUNT as u32
        );
        assert_eq!(
            super::compute_rescued_retries(Duration::from_millis(50), Duration::ZERO),
            0
        );
    }
}
