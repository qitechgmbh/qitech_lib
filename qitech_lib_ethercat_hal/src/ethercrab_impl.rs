use std::time::Duration;
use std::time::Instant;

use ethercrab::AlStatusCode;
use ethercrab::Command;
use ethercrab::DcSync;
use ethercrab::EtherCrabWireRead;
use ethercrab::EtherCrabWireSized;
use ethercrab::MainDevice;
use ethercrab::RegisterAddress;
use ethercrab::SubDevice;
use ethercrab::SubDeviceGroup;
use ethercrab::SubDeviceRef;
use ethercrab::SubDeviceState;
use ethercrab::error::Error;
use tokio::runtime::Runtime;

use crate::ChannelError;
use crate::MAX_SUBDEVICES;
use crate::PDI_LEN;
use crate::al_diagnostics::decode_al_status;
use crate::get_async_runtime;
use crate::sdo::SdoReadRequest;
use crate::sdo::SdoRequest;
use crate::sdo::SdoType;

/*
 Value type needs to have EtherCrabWireWriteSized at the least to be able to write with ethecrab
*/
pub fn sdo_write(
    maindevice: &MainDevice,
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    request: SdoRequest,
) -> Result<(), ChannelError> {
    for device in group.iter(maindevice) {
        if device.configured_address() == request.device_address {
            let runtime = get_async_runtime();

            let res = match request.type_flag {
                SdoType::U8 => runtime.block_on(device.sdo_write(
                    request.sdo_index.index as u16,
                    request.sdo_index.sub_index as u8,
                    request.data[0],
                )),
                SdoType::U16 => runtime.block_on(device.sdo_write(
                    request.sdo_index.index as u16,
                    request.sdo_index.sub_index as u8,
                    u16::from_le_bytes([request.data[0], request.data[1]]),
                )),
                SdoType::U32 => runtime.block_on(device.sdo_write(
                    request.sdo_index.index as u16,
                    request.sdo_index.sub_index as u8,
                    u32::from_le_bytes(request.data),
                )),
                SdoType::I16 => runtime.block_on(device.sdo_write(
                    request.sdo_index.index as u16,
                    request.sdo_index.sub_index as u8,
                    i16::from_le_bytes([request.data[0], request.data[1]]),
                )),
                SdoType::I32 => runtime.block_on(device.sdo_write(
                    request.sdo_index.index as u16,
                    request.sdo_index.sub_index as u8,
                    i32::from_le_bytes(request.data),
                )),
                SdoType::BOOL => {
                    let b: bool = request.data[0] == 1;
                    runtime.block_on(device.sdo_write(
                        request.sdo_index.index as u16,
                        request.sdo_index.sub_index as u8,
                        b,
                    ))
                }
            };
            return Ok(res?);
        }
    }
    Err(ChannelError::UnknownSubdevice(request.device_address))
}

pub fn sdo_read<T>(
    maindevice: &MainDevice,
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    request: SdoReadRequest,
) -> Result<T, ChannelError>
where
    T: EtherCrabWireRead + EtherCrabWireSized,
{
    for device in group.iter(maindevice) {
        if device.configured_address() == request.device_address {
            let runtime = get_async_runtime();
            let res: Result<T, Error> =
                runtime.block_on(device.sdo_read::<T>(request.index, request.sub_index as u8));
            return Ok(res?);
        }
    }
    Err(ChannelError::UnknownSubdevice(request.device_address))
}

pub fn eeprom_read(
    maindevice: &MainDevice,
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    device_address: u16,
    word_address: u16,
) -> Result<u16, ChannelError> {
    for device in group.iter(maindevice) {
        if device.configured_address() == device_address {
            let runtime = get_async_runtime();
            let res = runtime.block_on(device.eeprom_read::<u16>(maindevice, word_address));
            return Ok(res?);
        }
    }
    Err(ChannelError::UnknownSubdevice(device_address))
}

pub fn eeprom_write(
    maindevice: &MainDevice,
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    device_address: u16,
    word_address: u16,
    value: u16,
) -> Result<(), ChannelError> {
    for device in group.iter(maindevice) {
        if device.configured_address() == device_address {
            let runtime = get_async_runtime();
            let res =
                runtime.block_on(device.eeprom_write_dangerously(maindevice, word_address, value));
            return Ok(res?);
        }
    }
    Err(ChannelError::UnknownSubdevice(device_address))
}

pub fn enable_dc_sync(
    group: &mut SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: usize,
) -> Result<(), ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        for mut subdevice in group.iter_mut(maindevice) {
            if subdevice.configured_address() == device_address as u16 {
                subdevice.set_dc_sync(DcSync::Sync0);
                return Ok(());
            }
        }
        return Err(ChannelError::UnknownSubdevice(device_address as u16));
    })
}

pub fn enable_dc_sync01(
    group: &mut SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: usize,
    sync1_period: Duration,
) -> Result<(), ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        for mut subdevice in group.iter_mut(maindevice) {
            if subdevice.configured_address() == device_address as u16 {
                subdevice.set_dc_sync(DcSync::Sync01 { sync1_period });
                return Ok(());
            }
        }
        Err(ChannelError::UnknownSubdevice(device_address as u16))
    })
}

pub fn configure_oversampling(
    group: &mut SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: usize,
    oversampling_settings: &[(u16, u16)],
) -> Result<(), ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        for mut subdevice in group.iter_mut(maindevice) {
            if subdevice.configured_address() == device_address as u16 {
                subdevice.set_oversampling(oversampling_settings);
                return Ok(());
            }
        }
        Err(ChannelError::UnknownSubdevice(device_address as u16))
    })
}

/// Default ESC watchdog divider (`0x0400`) per ETG.1000.4 Table 42 (`(2498 + 2) * 40 ns = 100 us`).
const DEFAULT_WATCHDOG_DIVIDER: u16 = 2498;

/// ETG.1000.4 Table 35 AL Control request for SafeOp (`0x0004`).
const AL_CONTROL_SAFEOP: u16 = 0x0004;
/// ETG.1000.4 Table 35 AL Control request for PreOp with error acknowledgement (`0x0012`).
const AL_CONTROL_PREOP_ACK: u16 = 0x0012;

const SAFEOP_WATCHDOG_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SAFEOP_WATCHDOG_ACK_TIMEOUT: Duration = Duration::from_millis(500);
const SAFEOP_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Whether all subdevices on the bus were audited for SyncManager watchdog settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogBusCoverage {
    /// Every subdevice was explicitly configured, had the default watchdog evaluated/applied,
    /// or was confirmed to have no active `0x0420` register.
    Complete,
    /// At least one subdevice was not audited and may still run its default 100 ms watchdog.
    Partial,
}

impl WatchdogBusCoverage {
    pub(crate) fn after_probe(self, outcome: WatchdogProbeOutcome) -> Self {
        match outcome {
            WatchdogProbeOutcome::AllSettled => self,
            WatchdogProbeOutcome::TimedOut => Self::Partial,
        }
    }
}

/// Outcome of probing `PreOp+PDI -> SafeOp` on subdevices with modified SyncManager watchdogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogProbeOutcome {
    AllSettled,
    TimedOut,
}

/// Outcome of reading or writing an optional ESC watchdog register (`0x0420`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogRegisterAccess<T> {
    Value(T),
    Unsupported,
}

/// Tracked SyncManager watchdog state for one subdevice, used for `0x001F` fallback and
/// computing `op_mask_stale_threshold`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfiguredWatchdog {
    device_address: u16,
    name: String,
    divider: u16,
    original_ticks: Option<u16>,
    applied_ticks: u16,
    effective_duration: Duration,
    changed: bool,
    reverted: bool,
}

impl ConfiguredWatchdog {
    fn new(
        device_address: u16,
        name: String,
        divider: u16,
        original_ticks: Option<u16>,
        applied_ticks: u16,
    ) -> Self {
        let effective_duration = watchdog_ticks_to_duration(applied_ticks, divider);
        let changed = original_ticks.is_some_and(|orig| orig > 0 && applied_ticks != orig);
        Self {
            device_address,
            name,
            divider,
            original_ticks,
            applied_ticks,
            effective_duration,
            changed,
            reverted: false,
        }
    }

    fn unchanged(device_address: u16, name: String, divider: u16, original_ticks: u16) -> Self {
        Self::new(
            device_address,
            name,
            divider,
            Some(original_ticks),
            original_ticks,
        )
    }

    fn mark_reverted(&mut self, observed_ticks: Option<u16>) -> Option<WatchdogRevertSummary> {
        let original = self.original_ticks?;
        if let Some(observed) = observed_ticks
            && observed != original
        {
            tracing::warn!(
                device_address = self.device_address,
                device_name = %self.name,
                expected_ticks = original,
                observed_ticks = observed,
                "Post-restore 0x0420 read-back differed from pre-write watchdog ticks"
            );
        }
        let restored_ticks = observed_ticks.filter(|&t| t > 0).unwrap_or(original);
        let requested_ms = self.effective_duration.as_millis() as u64;
        let restored_duration = watchdog_ticks_to_duration(restored_ticks, self.divider);
        self.applied_ticks = restored_ticks;
        self.effective_duration = restored_duration;
        self.reverted = true;
        Some(WatchdogRevertSummary {
            requested_ms,
            restored_ticks,
            restored_ms: restored_duration.as_millis() as u64,
        })
    }

    pub(crate) fn device_address(&self) -> u16 {
        self.device_address
    }

    pub(crate) fn name(&self) -> &str {
        self.name.as_str()
    }

    pub(crate) fn original_ticks(&self) -> Option<u16> {
        self.original_ticks
    }

    pub(crate) fn active_effective_duration(&self) -> Option<Duration> {
        (!self.effective_duration.is_zero()).then_some(self.effective_duration)
    }

    pub(crate) fn needs_probe(&self) -> bool {
        self.changed
    }

    pub(crate) fn is_reverted(&self) -> bool {
        self.reverted
    }
}

/// Pure decision for whether to raise an active SyncManager watchdog (`0x0420`).
/// Enforces the safety invariant: never lower an existing watchdog, never write `0` ticks,
/// and skip subdevices whose watchdog is disabled (`0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogWriteDecision {
    Skip,
    KeepExisting,
    Write(u16),
}

fn decide_watchdog_action(original_ticks: u16, target_ticks: u16) -> WatchdogWriteDecision {
    if original_ticks == 0 || target_ticks == 0 {
        WatchdogWriteDecision::Skip
    } else if original_ticks >= target_ticks {
        WatchdogWriteDecision::KeepExisting
    } else {
        WatchdogWriteDecision::Write(target_ticks)
    }
}

/// Applies `target_duration` as a minimum floor to every subdevice whose active SyncManager
/// watchdog (`0x0420`) is `> 0` and shorter than `target_duration`. Subdevices without an
/// accessible `0x0420` register (`WorkingCounter`) are skipped and downgrade coverage to
/// [`WatchdogBusCoverage::Partial`]. Modified subdevices (including ambiguous transport write
/// failures) are appended into `configured` immediately so SafeOp `0x001F` probing can restore
/// their pre-write register value.
pub(crate) fn apply_default_sync_manager_watchdogs(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    target_duration: Duration,
    configured: &mut Vec<ConfiguredWatchdog>,
) -> Result<WatchdogBusCoverage, ChannelError> {
    get_async_runtime().block_on(apply_default_watchdogs_to_group(
        group,
        maindevice,
        target_duration,
        configured,
    ))
}

/// Probes `PreOp+PDI -> SafeOp` on subdevices whose SyncManager watchdog was modified before
/// calling `group.into_safe_op()`. Any subdevice rejecting the raised value with AL status
/// `0x001F` (`InvalidWatchdogConfiguration`) is acknowledged, restored to its previously read
/// pre-write `0x0420` register value, and re-requested into `SafeOp` without stalling the 20 s
/// group transition timeout.
pub(crate) fn probe_safeop_with_watchdog_fallback(
    maindevice: &MainDevice<'_>,
    configured: &mut [ConfiguredWatchdog],
) -> WatchdogProbeOutcome {
    if !configured.iter().any(ConfiguredWatchdog::needs_probe) {
        return WatchdogProbeOutcome::AllSettled;
    }

    let rt = get_async_runtime();
    let mut probe = WatchdogProbeState::new(configured);
    let started = Instant::now();

    while started.elapsed() < SAFEOP_WATCHDOG_PROBE_TIMEOUT && probe.has_pending() {
        step_watchdog_probe_round(rt, maindevice, &mut probe, configured, started);
        if probe.has_pending() && started.elapsed() < SAFEOP_WATCHDOG_PROBE_TIMEOUT {
            std::thread::sleep(SAFEOP_WATCHDOG_POLL_INTERVAL);
        }
    }

    probe.finish(configured)
}

/// Computes `op_mask_stale_threshold` as the minimum effective watchdog across all active
/// subdevices when bus coverage is [`WatchdogBusCoverage::Complete`]. When coverage is
/// [`WatchdogBusCoverage::Partial`], caps at `fallback_threshold` without ever clamping a shorter
/// known active watchdog upward.
pub(crate) fn compute_effective_stale_threshold(
    configured: &[ConfiguredWatchdog],
    coverage: WatchdogBusCoverage,
    fallback_threshold: Duration,
) -> Duration {
    let known_min = configured
        .iter()
        .filter_map(ConfiguredWatchdog::active_effective_duration)
        .min();
    match coverage {
        WatchdogBusCoverage::Complete => known_min.unwrap_or(fallback_threshold),
        WatchdogBusCoverage::Partial => {
            known_min.map_or(fallback_threshold, |min| min.min(fallback_threshold))
        }
    }
}

async fn apply_default_watchdogs_to_group(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice<'_>,
    target_duration: Duration,
    configured: &mut Vec<ConfiguredWatchdog>,
) -> Result<WatchdogBusCoverage, ChannelError> {
    let mut coverage = WatchdogBusCoverage::Complete;
    for subdevice in group.iter(maindevice) {
        if !apply_default_watchdog_to_subdevice(subdevice, target_duration, configured).await? {
            coverage = WatchdogBusCoverage::Partial;
        }
    }
    Ok(coverage)
}

/// Returns `Ok(true)` when the subdevice's watchdog state is fully known (`Complete` coverage),
/// or `Ok(false)` when `0x0420` returned `WorkingCounter` (unknown watchdog -> `Partial`).
async fn apply_default_watchdog_to_subdevice(
    subdevice: SubDeviceRef<'_, &SubDevice>,
    target_duration: Duration,
    configured: &mut Vec<ConfiguredWatchdog>,
) -> Result<bool, ChannelError> {
    let device_address = subdevice.configured_address();
    let divider = classify_watchdog_divider_read(
        subdevice
            .register_read::<u16>(RegisterAddress::WatchdogDivider)
            .await,
    )?;
    let WatchdogRegisterAccess::Value(original_ticks) = classify_watchdog_register_result(
        subdevice
            .register_read::<u16>(RegisterAddress::SyncManagerWatchdog)
            .await,
    )?
    else {
        return Ok(false);
    };

    let target_ticks = compute_sync_manager_watchdog_ticks(target_duration, divider);
    match decide_watchdog_action(original_ticks, target_ticks) {
        WatchdogWriteDecision::Skip => return Ok(true),
        WatchdogWriteDecision::KeepExisting => {
            configured.push(ConfiguredWatchdog::unchanged(
                device_address,
                subdevice.name().to_string(),
                divider,
                original_ticks,
            ));
            return Ok(true);
        }
        WatchdogWriteDecision::Write(_) => {}
    }

    let write_res = classify_watchdog_register_result(
        subdevice
            .register_write::<u16>(RegisterAddress::SyncManagerWatchdog, target_ticks)
            .await,
    );
    let write_outcome = match write_res {
        Ok(outcome) => outcome,
        Err(err) => {
            // The write may have reached the ESC before the reply timed out: record it so
            // SafeOp probing still inspects and can restore `original_ticks` on 0x001F.
            configured.push(ConfiguredWatchdog::new(
                device_address,
                subdevice.name().to_string(),
                divider,
                Some(original_ticks),
                target_ticks,
            ));
            return Err(err);
        }
    };
    if matches!(write_outcome, WatchdogRegisterAccess::Unsupported) {
        configured.push(ConfiguredWatchdog::unchanged(
            device_address,
            subdevice.name().to_string(),
            divider,
            original_ticks,
        ));
        return Ok(true);
    }

    let readback_res = classify_watchdog_register_result(
        subdevice
            .register_read::<u16>(RegisterAddress::SyncManagerWatchdog)
            .await,
    );
    let (readback_ticks, complete_coverage) = match readback_res {
        Ok(WatchdogRegisterAccess::Value(ticks)) if ticks > 0 => (ticks, true),
        Ok(WatchdogRegisterAccess::Value(_)) => (target_ticks, false),
        Ok(WatchdogRegisterAccess::Unsupported) => (target_ticks, false),
        Err(err) => {
            // Write succeeded (WKC=1) before read-back failed: still track for 0x001F fallback.
            configured.push(ConfiguredWatchdog::new(
                device_address,
                subdevice.name().to_string(),
                divider,
                Some(original_ticks),
                target_ticks,
            ));
            return Err(err);
        }
    };

    let entry = ConfiguredWatchdog::new(
        device_address,
        subdevice.name().to_string(),
        divider,
        Some(original_ticks),
        readback_ticks,
    );
    tracing::debug!(
        device_address = format_args!("{device_address:#06x}"),
        name = entry.name(),
        watchdog_divider = divider,
        original_ticks,
        requested_ticks = target_ticks,
        watchdog_ticks = readback_ticks,
        effective_ms = entry.effective_duration.as_millis() as u64,
        "applied minimum SyncManager watchdog"
    );
    configured.push(entry);
    Ok(complete_coverage)
}

struct WatchdogRevertSummary {
    requested_ms: u64,
    restored_ticks: u16,
    restored_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogProbeSlot {
    Settled,
    NeedSafeOpRequest,
    WaitingSafeOp,
    NeedStatusCode,
    NeedPreOpAck,
    WaitingPreOpAck { ack_sent_at: Instant },
    NeedRestoreWatchdog,
    NeedPostRestoreSafeOpRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogProbeOp {
    WriteAlControl { address: u16, value: u16 },
    ReadAlStatus { address: u16 },
    ReadAlStatusCode { address: u16 },
    WriteWatchdogTicks { address: u16, ticks: u16 },
}

enum WatchdogProbeIoResult {
    Write(Result<(), Error>),
    RestoreWrite(Result<Option<u16>, Error>),
    Status(Result<u16, Error>),
    StatusCode(Result<AlStatusCode, Error>),
}

struct WatchdogProbeState {
    slots: Vec<WatchdogProbeSlot>,
    last_errors: Vec<Option<String>>,
}

impl WatchdogProbeState {
    fn new(configured: &[ConfiguredWatchdog]) -> Self {
        let slots: Vec<_> = configured
            .iter()
            .map(|entry| {
                if entry.needs_probe() {
                    WatchdogProbeSlot::NeedSafeOpRequest
                } else {
                    WatchdogProbeSlot::Settled
                }
            })
            .collect();
        let last_errors = vec![None; slots.len()];
        Self { slots, last_errors }
    }

    fn has_pending(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| !matches!(slot, WatchdogProbeSlot::Settled))
    }

    fn finish(&self, configured: &[ConfiguredWatchdog]) -> WatchdogProbeOutcome {
        if !self.has_pending() {
            return WatchdogProbeOutcome::AllSettled;
        }
        self.log_unsettled(configured);
        WatchdogProbeOutcome::TimedOut
    }

    fn next_op(&self, idx: usize, entry: &ConfiguredWatchdog) -> Option<WatchdogProbeOp> {
        let address = entry.device_address();
        match *self.slots.get(idx)? {
            WatchdogProbeSlot::Settled => None,
            WatchdogProbeSlot::NeedSafeOpRequest
            | WatchdogProbeSlot::NeedPostRestoreSafeOpRequest => {
                Some(WatchdogProbeOp::WriteAlControl {
                    address,
                    value: AL_CONTROL_SAFEOP,
                })
            }
            WatchdogProbeSlot::WaitingSafeOp | WatchdogProbeSlot::WaitingPreOpAck { .. } => {
                Some(WatchdogProbeOp::ReadAlStatus { address })
            }
            WatchdogProbeSlot::NeedStatusCode => {
                Some(WatchdogProbeOp::ReadAlStatusCode { address })
            }
            WatchdogProbeSlot::NeedPreOpAck => Some(WatchdogProbeOp::WriteAlControl {
                address,
                value: AL_CONTROL_PREOP_ACK,
            }),
            WatchdogProbeSlot::NeedRestoreWatchdog => entry
                .original_ticks()
                .map(|ticks| WatchdogProbeOp::WriteWatchdogTicks { address, ticks }),
        }
    }

    fn apply_result(
        &mut self,
        idx: usize,
        entry: &mut ConfiguredWatchdog,
        result: WatchdogProbeIoResult,
        now: Instant,
    ) {
        match result {
            WatchdogProbeIoResult::Write(res) => self.on_write_result(idx, entry, res, None, now),
            WatchdogProbeIoResult::RestoreWrite(res) => match res {
                Ok(observed_ticks) => self.on_write_result(idx, entry, Ok(()), observed_ticks, now),
                Err(err) => self.on_write_result(idx, entry, Err(err), None, now),
            },
            WatchdogProbeIoResult::Status(res) => self.on_status_read(idx, entry, res, now),
            WatchdogProbeIoResult::StatusCode(res) => self.on_status_code_read(idx, entry, res),
        }
    }

    fn record_slot_error(&mut self, idx: usize, err: &Error) {
        if let Some(last_err) = self.last_errors.get_mut(idx) {
            *last_err = Some(err.to_string());
        }
    }

    fn on_write_result(
        &mut self,
        idx: usize,
        entry: &mut ConfiguredWatchdog,
        res: Result<(), Error>,
        restored_readback: Option<u16>,
        now: Instant,
    ) {
        let Some(&current) = self.slots.get(idx) else {
            return;
        };
        if let Err(err) = res {
            self.record_slot_error(idx, &err);
            tracing::debug!(
                device_address = format_args!("{:#06x}", entry.device_address()),
                name = entry.name(),
                phase = ?current,
                %err,
                "SyncManager watchdog probe write failed; retrying"
            );
            return;
        }
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };

        match *slot {
            WatchdogProbeSlot::NeedSafeOpRequest
            | WatchdogProbeSlot::NeedPostRestoreSafeOpRequest => {
                *slot = WatchdogProbeSlot::WaitingSafeOp;
            }
            WatchdogProbeSlot::NeedPreOpAck => {
                *slot = WatchdogProbeSlot::WaitingPreOpAck { ack_sent_at: now };
            }
            WatchdogProbeSlot::NeedRestoreWatchdog => {
                apply_watchdog_revert(entry, restored_readback);
                *slot = WatchdogProbeSlot::NeedPostRestoreSafeOpRequest;
            }
            _ => {}
        }
    }

    fn on_status_read(
        &mut self,
        idx: usize,
        entry: &ConfiguredWatchdog,
        res: Result<u16, Error>,
        now: Instant,
    ) {
        let Some(&current) = self.slots.get(idx) else {
            return;
        };
        let raw_status = match res {
            Ok(raw_status) => raw_status,
            Err(err) => {
                self.record_slot_error(idx, &err);
                tracing::debug!(
                    device_address = format_args!("{:#06x}", entry.device_address()),
                    name = entry.name(),
                    phase = ?current,
                    %err,
                    "failed to read AL status during watchdog probe; retrying"
                );
                if let Some(slot) = self.slots.get_mut(idx) {
                    maybe_retry_timed_out_preop_ack(slot, entry, now);
                }
                return;
            }
        };
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };

        let (state, error_flag) = decode_al_status(raw_status);
        match current {
            WatchdogProbeSlot::WaitingSafeOp => {
                advance_waiting_safeop(slot, state, error_flag);
            }
            WatchdogProbeSlot::WaitingPreOpAck { ack_sent_at } => {
                advance_waiting_preop_ack(slot, entry, raw_status, ack_sent_at, now);
            }
            _ => {}
        }
    }

    fn on_status_code_read(
        &mut self,
        idx: usize,
        entry: &ConfiguredWatchdog,
        res: Result<AlStatusCode, Error>,
    ) {
        let code = match res {
            Ok(code) => code,
            Err(err) => {
                self.record_slot_error(idx, &err);
                tracing::debug!(
                    device_address = format_args!("{:#06x}", entry.device_address()),
                    name = entry.name(),
                    %err,
                    "failed to read AL status code during watchdog probe; retrying"
                );
                return;
            }
        };
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };

        if code == AlStatusCode::InvalidWatchdogConfiguration
            && !entry.is_reverted()
            && entry.original_ticks().is_some()
        {
            *slot = WatchdogProbeSlot::NeedPreOpAck;
        } else {
            // Non-0x001F AL error (or 0x001F persisted after pre-write restore): stop probing so
            // `group.into_safe_op` reports the real AL error.
            *slot = WatchdogProbeSlot::Settled;
        }
    }

    fn log_unsettled(&self, configured: &[ConfiguredWatchdog]) {
        for (idx, (slot, entry)) in self.slots.iter().zip(configured.iter()).enumerate() {
            if matches!(slot, WatchdogProbeSlot::Settled) {
                continue;
            }
            let last_error = self.last_errors.get(idx).and_then(|err| err.as_deref());
            tracing::warn!(
                device_address = format_args!("{:#06x}", entry.device_address()),
                name = entry.name(),
                phase = ?slot,
                reverted = entry.is_reverted(),
                last_error,
                "SyncManager watchdog SafeOp probe timed out before subdevice settled"
            );
        }
    }
}

fn apply_watchdog_revert(entry: &mut ConfiguredWatchdog, observed_ticks: Option<u16>) {
    let Some(summary) = entry.mark_reverted(observed_ticks) else {
        return;
    };
    tracing::warn!(
        device_address = format_args!("{:#06x}", entry.device_address()),
        name = entry.name(),
        requested_ms = summary.requested_ms,
        restored_ticks = summary.restored_ticks,
        restored_ms = summary.restored_ms,
        "subdevice rejected raised SyncManager watchdog with 0x001F; restored pre-write register value"
    );
}

fn maybe_retry_timed_out_preop_ack(
    slot: &mut WatchdogProbeSlot,
    entry: &ConfiguredWatchdog,
    now: Instant,
) {
    if let WatchdogProbeSlot::WaitingPreOpAck { ack_sent_at } = *slot
        && now.saturating_duration_since(ack_sent_at) >= SAFEOP_WATCHDOG_ACK_TIMEOUT
    {
        tracing::warn!(
            device_address = format_args!("{:#06x}", entry.device_address()),
            name = entry.name(),
            "timed out waiting for PreOp ACK confirmation during watchdog fallback; retrying ACK"
        );
        *slot = WatchdogProbeSlot::NeedPreOpAck;
    }
}

fn advance_waiting_safeop(
    slot: &mut WatchdogProbeSlot,
    state: Option<SubDeviceState>,
    error_flag: bool,
) {
    if state == Some(SubDeviceState::SafeOp) && !error_flag {
        *slot = WatchdogProbeSlot::Settled;
    } else if error_flag {
        *slot = WatchdogProbeSlot::NeedStatusCode;
    }
}

fn advance_waiting_preop_ack(
    slot: &mut WatchdogProbeSlot,
    entry: &ConfiguredWatchdog,
    raw_status: u16,
    ack_sent_at: Instant,
    now: Instant,
) {
    let (state, error_flag) = decode_al_status(raw_status);
    if state == Some(SubDeviceState::PreOp) && !error_flag {
        *slot = WatchdogProbeSlot::NeedRestoreWatchdog;
    } else if now.saturating_duration_since(ack_sent_at) >= SAFEOP_WATCHDOG_ACK_TIMEOUT {
        tracing::warn!(
            device_address = format_args!("{:#06x}", entry.device_address()),
            name = entry.name(),
            raw_al_status = format_args!("{raw_status:#06x}"),
            "subdevice did not confirm PreOp without AL error after ACK; retrying ACK instead of writing 0x0420"
        );
        *slot = WatchdogProbeSlot::NeedPreOpAck;
    }
}

fn step_watchdog_probe_round(
    rt: &Runtime,
    maindevice: &MainDevice<'_>,
    probe: &mut WatchdogProbeState,
    configured: &mut [ConfiguredWatchdog],
    started: Instant,
) {
    for (idx, entry) in configured.iter_mut().enumerate() {
        if started.elapsed() >= SAFEOP_WATCHDOG_PROBE_TIMEOUT {
            break;
        }
        let Some(op) = probe.next_op(idx, entry) else {
            continue;
        };
        let result = execute_watchdog_probe_op(rt, maindevice, op);
        probe.apply_result(idx, entry, result, Instant::now());
    }
}

fn execute_watchdog_probe_op(
    rt: &Runtime,
    maindevice: &MainDevice<'_>,
    op: WatchdogProbeOp,
) -> WatchdogProbeIoResult {
    match op {
        WatchdogProbeOp::WriteAlControl { address, value } => {
            let res = rt
                .block_on(
                    Command::fpwr(address, RegisterAddress::AlControl.into())
                        .send_receive::<u16>(maindevice, value),
                )
                .map(|_| ());
            WatchdogProbeIoResult::Write(res)
        }
        WatchdogProbeOp::ReadAlStatus { address } => {
            let res = rt.block_on(
                Command::fprd(address, RegisterAddress::AlStatus.into()).receive::<u16>(maindevice),
            );
            WatchdogProbeIoResult::Status(res)
        }
        WatchdogProbeOp::ReadAlStatusCode { address } => {
            let res = rt.block_on(
                Command::fprd(address, RegisterAddress::AlStatusCode.into())
                    .receive::<AlStatusCode>(maindevice),
            );
            WatchdogProbeIoResult::StatusCode(res)
        }
        WatchdogProbeOp::WriteWatchdogTicks { address, ticks } => {
            let res = rt.block_on(async {
                Command::fpwr(address, RegisterAddress::SyncManagerWatchdog.into())
                    .send_receive::<u16>(maindevice, ticks)
                    .await?;
                let readback = Command::fprd(address, RegisterAddress::SyncManagerWatchdog.into())
                    .receive::<u16>(maindevice)
                    .await
                    .ok();
                Ok(readback)
            });
            WatchdogProbeIoResult::RestoreWrite(res)
        }
    }
}

fn classify_watchdog_divider_read(result: Result<u16, Error>) -> Result<u16, ChannelError> {
    result.or_else(|err| {
        if matches!(err, Error::WorkingCounter { .. }) {
            // ESCs that do not expose 0x0400 answer with WKC=0; fall back to ETG.1000.4 default.
            Ok(DEFAULT_WATCHDOG_DIVIDER)
        } else {
            Err(err.into())
        }
    })
}

fn classify_watchdog_register_result<T>(
    result: Result<T, Error>,
) -> Result<WatchdogRegisterAccess<T>, ChannelError> {
    result.map(WatchdogRegisterAccess::Value).or_else(|err| {
        if matches!(err, Error::WorkingCounter { .. }) {
            Ok(WatchdogRegisterAccess::Unsupported)
        } else {
            Err(err.into())
        }
    })
}

fn compute_sync_manager_watchdog_ticks(duration: Duration, watchdog_divider: u16) -> u16 {
    if duration.is_zero() {
        return 0;
    }
    // ETG.1000.4 section 6.3: one watchdog tick is (wdiv + 2) * 40 ns at the 25 MHz ESC clock.
    // Round up (`div_ceil`) so a requested minimum floor is never undershot by a partial tick.
    let tick_ns = (u128::from(watchdog_divider) + 2) * 40;
    let ticks = duration.as_nanos().div_ceil(tick_ns);
    if ticks > u128::from(u16::MAX) {
        tracing::warn!(
            requested_ms = duration.as_millis() as u64,
            watchdog_divider,
            clamped_ticks = u16::MAX,
            "requested SyncManager watchdog exceeds 16-bit ESC register maximum; clamping"
        );
    }
    ticks.clamp(1, u128::from(u16::MAX)) as u16
}

fn watchdog_ticks_to_duration(ticks: u16, watchdog_divider: u16) -> Duration {
    let ns = u128::from(ticks) * (u128::from(watchdog_divider) + 2) * 40;
    Duration::from_nanos(ns.min(u128::from(u64::MAX)) as u64)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use ethercrab::AlStatusCode;
    use ethercrab::error::Error;
    use ethercrab::error::TimeoutError;

    use super::AL_CONTROL_PREOP_ACK;
    use super::AL_CONTROL_SAFEOP;
    use super::ConfiguredWatchdog;
    use super::DEFAULT_WATCHDOG_DIVIDER;
    use super::SAFEOP_WATCHDOG_ACK_TIMEOUT;
    use super::WatchdogBusCoverage;
    use super::WatchdogProbeIoResult;
    use super::WatchdogProbeOp;
    use super::WatchdogProbeOutcome;
    use super::WatchdogProbeState;
    use super::WatchdogWriteDecision;
    use super::compute_effective_stale_threshold;
    use super::compute_sync_manager_watchdog_ticks;
    use super::decide_watchdog_action;
    use super::watchdog_ticks_to_duration;

    fn make_entry(
        addr: u16,
        original_ticks: Option<u16>,
        applied_ticks: u16,
    ) -> ConfiguredWatchdog {
        ConfiguredWatchdog::new(
            addr,
            format!("dev-{addr:#x}"),
            DEFAULT_WATCHDOG_DIVIDER,
            original_ticks,
            applied_ticks,
        )
    }

    fn wkc_err() -> Error {
        Error::WorkingCounter {
            expected: 1,
            received: 0,
        }
    }

    #[test]
    fn watchdog_ticks_roundtrip_and_safety_decision_invariant() {
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::from_millis(400), 1248),
            8000
        );
        assert_eq!(
            watchdog_ticks_to_duration(8000, 1248),
            Duration::from_millis(400)
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::from_nanos(1), DEFAULT_WATCHDOG_DIVIDER),
            1
        );
        // Sub-tick excess rounds UP (`div_ceil`) so the requested minimum floor is never undershot.
        assert_eq!(
            compute_sync_manager_watchdog_ticks(
                Duration::from_nanos(100_001),
                DEFAULT_WATCHDOG_DIVIDER
            ),
            2
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::ZERO, DEFAULT_WATCHDOG_DIVIDER),
            0
        );

        // Safety invariant: skip disabled (0) or zero target, never lower existing, only raise.
        assert_eq!(decide_watchdog_action(0, 4000), WatchdogWriteDecision::Skip);
        assert_eq!(decide_watchdog_action(1000, 0), WatchdogWriteDecision::Skip);
        assert_eq!(
            decide_watchdog_action(4000, 4000),
            WatchdogWriteDecision::KeepExisting
        );
        assert_eq!(
            decide_watchdog_action(5000, 4000),
            WatchdogWriteDecision::KeepExisting
        );
        assert_eq!(
            decide_watchdog_action(1000, 4000),
            WatchdogWriteDecision::Write(4000)
        );

        // Requesting 30 s clamps hardware to u16::MAX (6.5535 s at default divider), not 30 s.
        let clamped_ticks =
            compute_sync_manager_watchdog_ticks(Duration::from_secs(30), DEFAULT_WATCHDOG_DIVIDER);
        let clamped = make_entry(0x1001, Some(1000), clamped_ticks);
        assert_eq!(
            clamped.active_effective_duration(),
            Some(watchdog_ticks_to_duration(
                u16::MAX,
                DEFAULT_WATCHDOG_DIVIDER
            ))
        );
        assert!(clamped.needs_probe());
        assert!(!make_entry(0x1002, Some(1000), 1000).needs_probe());
        assert!(!make_entry(0x1003, None, 4000).needs_probe());
        assert!(!make_entry(0x1004, Some(0), 4000).needs_probe());
    }

    #[test]
    fn effective_stale_threshold_enforces_complete_coverage_and_tracks_shortest_watchdog() {
        let accepted = make_entry(0x1001, Some(1000), 4000);
        let mut reverted_300 = make_entry(0x1002, Some(3000), 4000);
        reverted_300.mark_reverted(None);
        let mut reverted_50 = make_entry(0x1003, Some(500), 4000);
        reverted_50.mark_reverted(Some(500));

        let ms = Duration::from_millis;
        assert_eq!(
            compute_effective_stale_threshold(
                std::slice::from_ref(&accepted),
                WatchdogBusCoverage::Partial,
                ms(80)
            ),
            ms(80)
        );
        // Partial coverage must STILL respect a shorter known watchdog (never clamp 50 ms up to 100 ms).
        assert_eq!(
            compute_effective_stale_threshold(
                &[accepted.clone(), reverted_50.clone()],
                WatchdogBusCoverage::Partial,
                ms(100)
            ),
            ms(50)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                std::slice::from_ref(&accepted),
                WatchdogBusCoverage::Complete,
                ms(100)
            ),
            ms(400)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[accepted, reverted_300],
                WatchdogBusCoverage::Complete,
                ms(100)
            ),
            ms(300)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[reverted_50],
                WatchdogBusCoverage::Complete,
                ms(100)
            ),
            ms(50)
        );

        // An unsettled probe timeout must downgrade coverage to Partial (capping threshold to fallback).
        let entries = [make_entry(0x1001, Some(1000), 4000)];
        let probe = WatchdogProbeState::new(&entries);
        let outcome = probe.finish(&entries);
        assert_eq!(outcome, WatchdogProbeOutcome::TimedOut);
        assert_eq!(
            compute_effective_stale_threshold(
                &entries,
                WatchdogBusCoverage::Complete.after_probe(outcome),
                ms(100)
            ),
            ms(100)
        );
    }

    #[test]
    fn watchdog_probe_retries_errors_requires_preop_ack_and_reverts_only_after_confirmed_write() {
        let mut entries = [make_entry(0x1001, Some(1000), 4000)];
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();
        let safeop = Some(WatchdogProbeOp::WriteAlControl {
            address: 0x1001,
            value: AL_CONTROL_SAFEOP,
        });
        let ack = Some(WatchdogProbeOp::WriteAlControl {
            address: 0x1001,
            value: AL_CONTROL_PREOP_ACK,
        });
        let read_status = Some(WatchdogProbeOp::ReadAlStatus { address: 0x1001 });
        let read_code = Some(WatchdogProbeOp::ReadAlStatusCode { address: 0x1001 });
        let restore = Some(WatchdogProbeOp::WriteWatchdogTicks {
            address: 0x1001,
            ticks: 1000,
        });

        // SafeOp write retries on WKC error before advancing to AL status read.
        assert_eq!(probe.next_op(0, &entries[0]), safeop);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Err(wkc_err())),
            t0,
        );
        assert_eq!(probe.next_op(0, &entries[0]), safeop);
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);

        // PreOp+ERR (0x0012) reads AL status code; transient read errors retry instead of settling.
        assert_eq!(probe.next_op(0, &entries[0]), read_status);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t0,
        );
        assert_eq!(probe.next_op(0, &entries[0]), read_code);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Err(wkc_err())),
            t0,
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Err(Error::Timeout(TimeoutError::Pdu))),
            t0,
        );
        assert_eq!(probe.next_op(0, &entries[0]), read_code);

        // 0x001F triggers PreOp ACK; ACK retries on write error or latched-error timeout,
        // and non-PreOp states (0x0000, 0x0001) never trigger a premature 0x0420 write.
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        assert_eq!(probe.next_op(0, &entries[0]), ack);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Err(wkc_err())),
            t0,
        );
        assert_eq!(probe.next_op(0, &entries[0]), ack);
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);

        let t_ack = t0 + SAFEOP_WATCHDOG_ACK_TIMEOUT;
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t_ack,
        );
        assert_eq!(probe.next_op(0, &entries[0]), ack);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_ack,
        );
        for non_preop in [0x0000u16, 0x0001u16] {
            probe.apply_result(
                0,
                &mut entries[0],
                WatchdogProbeIoResult::Status(Ok(non_preop)),
                t_ack + Duration::from_millis(5),
            );
            assert_eq!(probe.next_op(0, &entries[0]), read_status);
        }

        // Confirmed PreOp (0x0002) restores pre-write ticks; is_reverted stays false until write succeeds.
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0002)),
            t_ack + Duration::from_millis(10),
        );
        assert_eq!(probe.next_op(0, &entries[0]), restore);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::RestoreWrite(Err(wkc_err())),
            t_ack + Duration::from_millis(20),
        );
        assert!(!entries[0].is_reverted());
        assert_eq!(probe.next_op(0, &entries[0]), restore);

        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::RestoreWrite(Ok(Some(1000))),
            t_ack + Duration::from_millis(30),
        );
        assert!(entries[0].is_reverted());
        assert_eq!(
            entries[0].active_effective_duration(),
            Some(Duration::from_millis(100))
        );
        assert_eq!(probe.next_op(0, &entries[0]), safeop);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_ack + Duration::from_millis(40),
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0004)),
            t_ack + Duration::from_millis(50),
        );
        assert_eq!(probe.finish(&entries), WatchdogProbeOutcome::AllSettled);
    }

    #[test]
    fn watchdog_probe_settles_on_non_001f_or_repeated_001f_after_restore() {
        let mut entries = [
            make_entry(0x1001, Some(1000), 4000),
            make_entry(0x1002, Some(1000), 4000),
        ];
        entries[1].mark_reverted(Some(1000));
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();

        for (idx, entry) in entries.iter_mut().enumerate() {
            probe.apply_result(idx, entry, WatchdogProbeIoResult::Write(Ok(())), t0);
            probe.apply_result(idx, entry, WatchdogProbeIoResult::Status(Ok(0x0012)), t0);
        }

        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidDcSyncConfiguration)),
            t0,
        );
        assert!(!entries[0].is_reverted());
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        assert!(!probe.has_pending());
    }
}
