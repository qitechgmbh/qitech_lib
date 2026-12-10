use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::{Duration, Instant};

use ethercrab::{AlStatusCode, Command, MainDevice, RegisterAddress, SubDeviceState};

use crate::op_recovery::{
    AL_CONTROL_OP, AL_CONTROL_SAFEOP_ACK, InspectDecision, OpRecoveryTracker, RecoveryAction,
    RecoveryEvent,
};

pub(crate) const OP_MASK_STALE_THRESHOLD: Duration = Duration::from_millis(100);
pub(crate) const MAX_RESCUED_RETRIES: u32 = 2;

/// Estimates how many internal PDU retries `tx_rx_dc` needed before succeeding, capped to
/// `RetryBehaviour::Count(2)`. Returns `0` for normal cycles below `pdu_timeout`.
pub(crate) fn compute_rescued_retries(elapsed: Duration, pdu_timeout: Duration) -> u32 {
    let timeout_ns = pdu_timeout.as_nanos();
    if timeout_ns == 0 {
        return 0;
    }
    let elapsed_ns = elapsed.as_nanos();
    if elapsed_ns < timeout_ns {
        return 0;
    }
    (elapsed_ns / timeout_ns).min(u128::from(MAX_RESCUED_RETRIES)) as u32
}

pub(crate) fn parse_carrier_down(bytes: &[u8]) -> Option<bool> {
    let byte = bytes.iter().copied().find(|b| !b.is_ascii_whitespace())?;
    match byte {
        b'0' => Some(true),
        b'1' => Some(false),
        _ => None,
    }
}

/// Reads `/sys/class/net/<iface>/carrier` into a stack buffer with zero heap allocation.
/// Returns `true` when the kernel reports carrier `0` or `EINVAL` (interface administratively down).
pub(crate) fn read_carrier_down(path: &Path) -> bool {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) => return err.raw_os_error() == Some(libc::EINVAL),
    };
    let mut buf = [0u8; 8];
    match file.read(&mut buf) {
        Ok(n) => parse_carrier_down(&buf[..n]).unwrap_or(false),
        Err(err) => err.raw_os_error() == Some(libc::EINVAL),
    }
}

/// Outcome of recording a single failed cyclic `tx_rx_dc` exchange in OP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpFailureOutcome {
    pub(crate) consecutive_failures: u32,
    pub(crate) failure_duration: Duration,
    pub(crate) fatal: bool,
    pub(crate) mark_op_mask_stale: bool,
}

/// Tracks cyclic `tx_rx_dc` failure streaks, wall-clock abort limits, and post-outage stability.
pub(crate) struct OpFailureTracker {
    consecutive_failures: u32,
    first_failure_at: Option<Instant>,
    stable_tx_rx_cycles: u32,
    required_stable_cycles: u32,
    max_consecutive_failures: u32,
    max_failure_duration: Option<Duration>,
    op_mask_stale_threshold: Duration,
}

impl OpFailureTracker {
    pub(crate) fn new(
        required_stable_cycles: u32,
        max_consecutive_failures: u32,
        max_failure_duration: Option<Duration>,
        op_mask_stale_threshold: Duration,
    ) -> Self {
        Self {
            consecutive_failures: 0,
            first_failure_at: None,
            stable_tx_rx_cycles: required_stable_cycles,
            required_stable_cycles,
            max_consecutive_failures,
            max_failure_duration,
            op_mask_stale_threshold: op_mask_stale_threshold.max(OP_MASK_STALE_THRESHOLD),
        }
    }

    /// Records a successful cyclic exchange. Returns `(recovered_after_failures, outage_ms)` when
    /// recovering from a failure streak.
    pub(crate) fn record_success(&mut self, now: Instant) -> Option<(u32, u64)> {
        self.stable_tx_rx_cycles = self.stable_tx_rx_cycles.saturating_add(1);
        if self.consecutive_failures == 0 {
            return None;
        }
        let recovered_after = self.consecutive_failures;
        let outage_ms = self
            .first_failure_at
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64)
            .unwrap_or(0);
        self.consecutive_failures = 0;
        Some((recovered_after, outage_ms))
    }

    pub(crate) fn record_failure(
        &mut self,
        now: Instant,
        error: &ethercrab::error::Error,
    ) -> OpFailureOutcome {
        if self.consecutive_failures == 0 {
            self.first_failure_at = Some(now);
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let failure_duration = self
            .first_failure_at
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        self.stable_tx_rx_cycles = 0;
        let fatal = should_abort_op_cycle(
            error,
            self.consecutive_failures,
            self.max_consecutive_failures,
            failure_duration,
            self.max_failure_duration,
        );
        OpFailureOutcome {
            consecutive_failures: self.consecutive_failures,
            failure_duration,
            fatal,
            mark_op_mask_stale: failure_duration >= self.op_mask_stale_threshold,
        }
    }

    pub(crate) fn is_stable_for_recovery(&self) -> bool {
        self.stable_tx_rx_cycles >= self.required_stable_cycles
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
        states: &[SubDeviceState],
        addresses: &[u16],
        all_op: bool,
        now: Instant,
        all_op_atomic: &AtomicBool,
        mask_atomic: &AtomicU32,
    ) -> bool {
        let op_mask = compute_subdevice_op_mask(states, addresses);
        all_op_atomic.store(all_op, Relaxed);
        mask_atomic.store(op_mask, Relaxed);

        if !all_op && !self.op_drop_logged {
            self.op_drop_logged = true;
            self.op_lost_since = Some(now);
            tracing::error!(
                ?states,
                "one or more EtherCAT subdevices left OP during cyclic exchange"
            );
        } else if all_op {
            self.op_drop_logged = false;
            if let Some(since) = self.op_lost_since.take() {
                tracing::debug!(
                    not_all_op_ms = now.saturating_duration_since(since).as_millis() as u64,
                    "all EtherCAT subdevices back in OP"
                );
            }
        }
        all_op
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

/// Whether a failed `tx_rx_dc` may succeed on the next cycle. Errors `tx_rx_dc` can't
/// transiently recover from (state transitions, SDO, EEPROM, socket death) remain fatal.
pub(crate) fn is_retryable(error: &ethercrab::error::Error) -> bool {
    use ethercrab::error::{Error, PduError};
    matches!(
        error,
        Error::Timeout(_)
            | Error::Wire(_)
            | Error::WorkingCounter { .. }
            | Error::Pdu(
                PduError::Decode
                    | PduError::InvalidIndex(_)
                    | PduError::Validation(_)
                    | PduError::InvalidFrameState
                    | PduError::SwapState
            )
    )
}

pub(crate) fn should_abort_op_cycle(
    error: &ethercrab::error::Error,
    consecutive_failures: u32,
    max_consecutive_failures: u32,
    failure_duration: Duration,
    max_failure_duration: Option<Duration>,
) -> bool {
    if !is_retryable(error) {
        return true;
    }
    if consecutive_failures > max_consecutive_failures {
        return true;
    }
    if let Some(max_duration) = max_failure_duration
        && failure_duration >= max_duration
    {
        return true;
    }
    false
}

pub(crate) fn drain_recovery_events(
    tracker: &mut OpRecoveryTracker,
    subdevice_addresses: &[u16],
    is_startup_ramp: bool,
) {
    while let Some(event) = tracker.take_event() {
        match event {
            RecoveryEvent::Recovered {
                index,
                attempts_in_window,
                downtime,
                last_status_code,
            } => {
                let addr = subdevice_addresses[index];
                tracing::debug!(
                    device_address = format_args!("{addr:#06x}"),
                    attempts_in_window,
                    downtime_ms = downtime.as_millis() as u64,
                    ?last_status_code,
                    "{}",
                    if is_startup_ramp {
                        "subdevice recovered to OP during startup ramp"
                    } else {
                        "subdevice recovered to OP"
                    }
                );
            }
            RecoveryEvent::NonTargetLockedOut {
                index,
                state,
                vendor_id,
                product_id,
            } if !is_startup_ramp => {
                let addr = subdevice_addresses[index];
                tracing::warn!(
                    device_address = format_args!("{addr:#06x}"),
                    %state,
                    vendor_id = format_args!("{vendor_id:#06x}"),
                    product_id = format_args!("{product_id:#010x}"),
                    "subdevice left OP and is outside op_recovery identity allowlist"
                );
            }
            RecoveryEvent::NonTargetLockedOut { .. } => {}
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
                reason,
                "locking out OP recovery for subdevice"
            );
        }
        InspectDecision::RetryReadFailure { inspect_failures } => {
            if inspect_failures == 1 || inspect_failures % 10 == 0 {
                tracing::warn!(
                    device_address = format_args!("{addr:#06x}"),
                    inspect_failures,
                    "transient AL status register read failure during OP recovery inspect; retrying"
                );
            }
        }
    }
}

pub(crate) async fn service_op_recovery(
    tracker: &mut OpRecoveryTracker,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    now: Instant,
) {
    let Some(action) = tracker.next_action(now) else {
        return;
    };

    match action {
        RecoveryAction::InspectStatus { index } => {
            let addr = subdevice_addresses[index];
            let status_res = Command::fprd(addr, RegisterAddress::AlStatus.into())
                .receive::<u16>(maindevice)
                .await
                .map_err(|_| ());
            let decision = tracker.on_inspect_status_result(index, status_res, Instant::now());
            log_inspect_decision(addr, decision);
        }
        RecoveryAction::InspectCode { index } => {
            let addr = subdevice_addresses[index];
            let code_res = Command::fprd(addr, RegisterAddress::AlStatusCode.into())
                .receive::<AlStatusCode>(maindevice)
                .await
                .ok();
            let decision = tracker.on_inspect_code_result(index, code_res, Instant::now());
            log_inspect_decision(addr, decision);
        }
        RecoveryAction::WriteAck { index } => {
            let addr = subdevice_addresses[index];
            let res = Command::fpwr(addr, RegisterAddress::AlControl.into())
                .send_receive::<u16>(maindevice, AL_CONTROL_SAFEOP_ACK)
                .await;
            match &res {
                Ok(_) => tracing::debug!(
                    device_address = format_args!("{addr:#06x}"),
                    "acknowledged SafeOp error in AL Control"
                ),
                Err(err) => tracing::warn!(
                    device_address = format_args!("{addr:#06x}"),
                    %err,
                    "failed to acknowledge SafeOp error in AL Control"
                ),
            }
            tracker.on_write_result(index, true, res.is_ok(), Instant::now());
        }
        RecoveryAction::WriteOp { index } => {
            let addr = subdevice_addresses[index];
            let res = Command::fpwr(addr, RegisterAddress::AlControl.into())
                .send_receive::<u16>(maindevice, AL_CONTROL_OP)
                .await;
            match &res {
                Ok(_) => tracing::debug!(
                    device_address = format_args!("{addr:#06x}"),
                    "requested OP transition in AL Control"
                ),
                Err(err) => tracing::warn!(
                    device_address = format_args!("{addr:#06x}"),
                    %err,
                    "failed to request OP transition in AL Control"
                ),
            }
            tracker.on_write_result(index, false, res.is_ok(), Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        OP_MASK_STALE_THRESHOLD, OpFailureTracker, compute_rescued_retries,
        compute_subdevice_op_mask, parse_carrier_down, read_carrier_down, should_abort_op_cycle,
    };
    use ethercrab::SubDeviceState;
    use ethercrab::error::{Error, TimeoutError};
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn should_abort_op_cycle_respects_retryability_count_and_wall_clock_duration() {
        let timeout_err = Error::Timeout(TimeoutError::Pdu);
        let cap = Some(Duration::from_secs(3));

        assert!(!should_abort_op_cycle(
            &timeout_err,
            250,
            3000,
            Duration::from_millis(2999),
            cap
        ));
        assert!(should_abort_op_cycle(
            &timeout_err,
            250,
            3000,
            Duration::from_millis(3000),
            cap
        ));
        assert!(should_abort_op_cycle(
            &timeout_err,
            3001,
            3000,
            Duration::from_millis(500),
            cap
        ));
        assert!(should_abort_op_cycle(
            &Error::StateTransition,
            1,
            3000,
            Duration::from_millis(1),
            cap
        ));
        assert!(should_abort_op_cycle(
            &Error::SendFrame,
            1,
            3000,
            Duration::from_millis(1),
            cap
        ));
        assert!(!should_abort_op_cycle(
            &timeout_err,
            5,
            5,
            Duration::from_secs(10),
            None
        ));
    }

    #[test]
    fn op_failure_tracker_marks_mask_stale_and_resets_stability_until_recovered() {
        let mut tracker = OpFailureTracker::new(
            3,
            100,
            Some(Duration::from_secs(5)),
            OP_MASK_STALE_THRESHOLD,
        );
        let t0 = Instant::now();
        let timeout = Error::Timeout(TimeoutError::Pdu);

        assert!(tracker.is_stable_for_recovery());
        let first = tracker.record_failure(t0, &timeout);
        assert!(!first.fatal);
        assert!(!first.mark_op_mask_stale);
        assert!(!tracker.is_stable_for_recovery());

        let stale = tracker.record_failure(t0 + OP_MASK_STALE_THRESHOLD, &timeout);
        assert!(!stale.fatal);
        assert!(stale.mark_op_mask_stale);

        // Recovering reports streak & outage and requires 3 consecutive successes for stability.
        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(150)),
            Some((2, 150))
        );
        assert!(!tracker.is_stable_for_recovery());
        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(151)),
            None
        );
        assert!(!tracker.is_stable_for_recovery());
        assert_eq!(
            tracker.record_success(t0 + Duration::from_millis(152)),
            None
        );
        assert!(tracker.is_stable_for_recovery());
    }

    #[test]
    fn op_failure_tracker_honors_raised_watchdog_stale_threshold_and_clamps_floor_to_100ms() {
        let t0 = Instant::now();
        let timeout = Error::Timeout(TimeoutError::Pdu);

        let mut raised = OpFailureTracker::new(
            3,
            100,
            Some(Duration::from_secs(5)),
            Duration::from_millis(400),
        );
        assert!(!raised.record_failure(t0, &timeout).mark_op_mask_stale);
        assert!(
            !raised
                .record_failure(t0 + Duration::from_millis(100), &timeout)
                .mark_op_mask_stale
        );
        assert!(
            !raised
                .record_failure(t0 + Duration::from_millis(399), &timeout)
                .mark_op_mask_stale
        );
        assert!(
            raised
                .record_failure(t0 + Duration::from_millis(400), &timeout)
                .mark_op_mask_stale
        );

        let mut floor_clamped = OpFailureTracker::new(
            3,
            100,
            Some(Duration::from_secs(5)),
            Duration::from_millis(20),
        );
        assert!(
            !floor_clamped
                .record_failure(t0, &timeout)
                .mark_op_mask_stale
        );
        assert!(
            !floor_clamped
                .record_failure(t0 + Duration::from_millis(99), &timeout)
                .mark_op_mask_stale
        );
        assert!(
            floor_clamped
                .record_failure(t0 + Duration::from_millis(100), &timeout)
                .mark_op_mask_stale
        );
    }

    #[test]
    fn compute_rescued_retries_counts_timeout_multiples_and_caps_at_two() {
        let timeout = Duration::from_millis(25);
        assert_eq!(
            compute_rescued_retries(Duration::from_micros(250), timeout),
            0
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(24), timeout),
            0
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(25), timeout),
            1
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(49), timeout),
            1
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(50), timeout),
            2
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(200), timeout),
            2
        );
        assert_eq!(
            compute_rescued_retries(Duration::from_millis(50), Duration::ZERO),
            0
        );
    }

    #[test]
    fn carrier_parsing_and_file_read_distinguish_link_down_from_up_and_missing() {
        assert_eq!(parse_carrier_down(b"0\n"), Some(true));
        assert_eq!(parse_carrier_down(b" 0 \r\n"), Some(true));
        assert_eq!(parse_carrier_down(b"1\n"), Some(false));
        assert_eq!(parse_carrier_down(b""), None);
        assert_eq!(parse_carrier_down(b"x\n"), None);

        let dir = std::env::temp_dir().join(format!("qitech-carrier-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let down_path = dir.join("carrier_down");
        let up_path = dir.join("carrier_up");
        std::fs::write(&down_path, b"0\n").unwrap();
        std::fs::write(&up_path, b"1\n").unwrap();

        assert!(read_carrier_down(&down_path));
        assert!(!read_carrier_down(&up_path));
        assert!(!read_carrier_down(Path::new("/nonexistent/carrier/file")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_subdevice_op_mask_tracks_station_addresses_and_ignores_out_of_range() {
        assert_eq!(crate::subdevice_op_bit(0x0fff), None);
        assert_eq!(crate::subdevice_op_bit(0x1000), Some(1 << 0));
        assert_eq!(crate::subdevice_op_bit(0x1004), Some(1 << 4));
        assert_eq!(crate::subdevice_op_bit(0x1020), None);

        let states = [
            SubDeviceState::Op,
            SubDeviceState::Op,
            SubDeviceState::Op,
            SubDeviceState::SafeOp,
            SubDeviceState::Op,
            SubDeviceState::Op,
        ];
        let addrs = [0x1000, 0x1001, 0x1002, 0x1003, 0x1004, 0x2000];
        let mask = compute_subdevice_op_mask(&states, &addrs);
        assert_eq!(mask, (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4));
        assert!(!crate::is_subdevice_operational_in_mask(mask, 0x1003));
        assert!(crate::is_subdevice_operational_in_mask(mask, 0x1004));
        assert!(!crate::is_subdevice_operational_in_mask(mask, 0x2000));
    }
}
