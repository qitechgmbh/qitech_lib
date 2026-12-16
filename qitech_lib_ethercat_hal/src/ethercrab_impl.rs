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
use crate::op_cycle::OP_MASK_STALE_THRESHOLD;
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
pub(crate) const DEFAULT_WATCHDOG_DIVIDER: u16 = 2498;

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
    /// At least one subdevice was not audited and may still run its 100 ms factory watchdog.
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
pub(crate) enum WatchdogRegisterAccess<T> {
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

    /// Inserts or updates an explicit PreOp watchdog override while preserving the originally read
    /// factory `0x0420` value across repeated configurations of the same address.
    pub(crate) fn record_explicit_override(
        configured: &mut Vec<Self>,
        explicit_addresses: &mut Vec<u16>,
        entry: Self,
    ) {
        if !explicit_addresses.contains(&entry.device_address) {
            explicit_addresses.push(entry.device_address);
        }
        if let Some(existing) = configured
            .iter_mut()
            .find(|item| item.device_address == entry.device_address)
        {
            existing.reconfigure_from(&entry);
            return;
        }
        configured.push(entry);
    }

    fn reconfigure_from(&mut self, updated: &Self) {
        self.divider = updated.divider;
        self.applied_ticks = updated.applied_ticks;
        self.effective_duration = updated.effective_duration;
        self.changed = self
            .original_ticks
            .is_some_and(|orig| orig > 0 && updated.applied_ticks != orig);
        self.reverted = false;
    }

    fn mark_reverted(&mut self) -> Option<WatchdogRevertSummary> {
        let restored_ticks = self.original_ticks?;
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

pub(crate) fn set_sync_manager_watchdog_tracked(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: u16,
    duration: Duration,
) -> Result<ConfiguredWatchdog, ChannelError> {
    let rt = get_async_runtime();
    let Some(subdevice) = group
        .iter(maindevice)
        .find(|dev| dev.configured_address() == device_address)
    else {
        return Err(ChannelError::UnknownSubdevice(device_address));
    };
    rt.block_on(configure_explicit_subdevice_watchdog(subdevice, duration))
}

/// Applies `target_duration` to every subdevice without an explicit override whose factory
/// SyncManager watchdog (`0x0420`) is active (`> 0`) and shorter than `target_duration`.
/// Subdevices without an accessible `0x0420` register (`WorkingCounter`) are skipped cleanly.
/// Already-modified subdevices are appended into `configured` immediately so a mid-bus transport
/// error never drops them from `0x001F` SafeOp fallback probing.
pub(crate) fn apply_default_sync_manager_watchdogs(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    target_duration: Duration,
    explicit_addresses: &[u16],
    configured: &mut Vec<ConfiguredWatchdog>,
) -> Result<(), ChannelError> {
    get_async_runtime().block_on(apply_default_watchdogs_to_group(
        group,
        maindevice,
        target_duration,
        explicit_addresses,
        configured,
    ))
}

/// Probes `PreOp+PDI -> SafeOp` on subdevices whose SyncManager watchdog was modified before
/// calling `group.into_safe_op()`. Any subdevice rejecting the raised value with AL status
/// `0x001F` (`InvalidWatchdogConfiguration`) is acknowledged, restored to its previously read
/// factory `0x0420` register value, and re-requested into `SafeOp` without stalling the 20 s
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
/// subdevices (floored at [`OP_MASK_STALE_THRESHOLD`]). Keeps the 100 ms cap whenever bus
/// coverage is [`WatchdogBusCoverage::Partial`] so uncovered terminals are not masked.
pub(crate) fn compute_effective_stale_threshold(
    configured: &[ConfiguredWatchdog],
    coverage: WatchdogBusCoverage,
    fallback_threshold: Duration,
) -> Duration {
    if coverage == WatchdogBusCoverage::Partial {
        return OP_MASK_STALE_THRESHOLD;
    }
    let min_active = configured
        .iter()
        .filter_map(ConfiguredWatchdog::active_effective_duration)
        .min();
    min_active
        .unwrap_or(fallback_threshold)
        .max(OP_MASK_STALE_THRESHOLD)
}

async fn apply_default_watchdogs_to_group(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice<'_>,
    target_duration: Duration,
    explicit_addresses: &[u16],
    configured: &mut Vec<ConfiguredWatchdog>,
) -> Result<(), ChannelError> {
    for subdevice in group.iter(maindevice) {
        if explicit_addresses.contains(&subdevice.configured_address()) {
            continue;
        }
        if let Some(entry) = apply_default_watchdog_to_subdevice(subdevice, target_duration).await?
        {
            configured.push(entry);
        }
    }
    Ok(())
}

async fn configure_explicit_subdevice_watchdog(
    subdevice: SubDeviceRef<'_, &SubDevice>,
    duration: Duration,
) -> Result<ConfiguredWatchdog, ChannelError> {
    let device_address = subdevice.configured_address();
    let divider = classify_watchdog_divider_read(
        subdevice
            .register_read::<u16>(RegisterAddress::WatchdogDivider)
            .await,
    )?;
    let original_ticks = match classify_watchdog_register_result(
        subdevice
            .register_read::<u16>(RegisterAddress::SyncManagerWatchdog)
            .await,
    )? {
        WatchdogRegisterAccess::Value(ticks) => Some(ticks),
        WatchdogRegisterAccess::Unsupported => None,
    };
    let ticks = compute_sync_manager_watchdog_ticks(duration, divider);
    subdevice
        .register_write::<u16>(RegisterAddress::SyncManagerWatchdog, ticks)
        .await?;

    let entry = ConfiguredWatchdog::new(
        device_address,
        subdevice.name().to_string(),
        divider,
        original_ticks,
        ticks,
    );
    tracing::debug!(
        device_address = format_args!("{device_address:#06x}"),
        watchdog_divider = divider,
        ?original_ticks,
        watchdog_ticks = ticks,
        effective_ms = entry.effective_duration.as_millis() as u64,
        "configured SyncManager watchdog"
    );
    Ok(entry)
}

async fn apply_default_watchdog_to_subdevice(
    subdevice: SubDeviceRef<'_, &SubDevice>,
    target_duration: Duration,
) -> Result<Option<ConfiguredWatchdog>, ChannelError> {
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
        return Ok(None);
    };

    if original_ticks == 0 {
        return Ok(None);
    }

    let target_ticks = compute_sync_manager_watchdog_ticks(target_duration, divider);
    if original_ticks >= target_ticks {
        return Ok(Some(ConfiguredWatchdog::unchanged(
            device_address,
            subdevice.name().to_string(),
            divider,
            original_ticks,
        )));
    }

    let write_outcome = classify_watchdog_register_result(
        subdevice
            .register_write::<u16>(RegisterAddress::SyncManagerWatchdog, target_ticks)
            .await,
    )?;
    if matches!(write_outcome, WatchdogRegisterAccess::Unsupported) {
        return Ok(Some(ConfiguredWatchdog::unchanged(
            device_address,
            subdevice.name().to_string(),
            divider,
            original_ticks,
        )));
    }

    let entry = ConfiguredWatchdog::new(
        device_address,
        subdevice.name().to_string(),
        divider,
        Some(original_ticks),
        target_ticks,
    );
    tracing::debug!(
        device_address = format_args!("{device_address:#06x}"),
        name = entry.name(),
        watchdog_divider = divider,
        original_ticks,
        watchdog_ticks = target_ticks,
        effective_ms = entry.effective_duration.as_millis() as u64,
        "applied default SyncManager watchdog"
    );
    Ok(Some(entry))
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
    Status(Result<u16, Error>),
    StatusCode(Result<AlStatusCode, Error>),
}

struct WatchdogProbeState {
    slots: Vec<WatchdogProbeSlot>,
}

impl WatchdogProbeState {
    fn new(configured: &[ConfiguredWatchdog]) -> Self {
        let slots = configured
            .iter()
            .map(|entry| {
                if entry.needs_probe() {
                    WatchdogProbeSlot::NeedSafeOpRequest
                } else {
                    WatchdogProbeSlot::Settled
                }
            })
            .collect();
        Self { slots }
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
            WatchdogProbeIoResult::Write(res) => self.on_write_result(idx, entry, res, now),
            WatchdogProbeIoResult::Status(res) => self.on_status_read(idx, entry, res, now),
            WatchdogProbeIoResult::StatusCode(res) => self.on_status_code_read(idx, entry, res),
        }
    }

    fn on_write_result(
        &mut self,
        idx: usize,
        entry: &mut ConfiguredWatchdog,
        res: Result<(), Error>,
        now: Instant,
    ) {
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let Ok(()) = res.inspect_err(|err| {
            tracing::warn!(
                device_address = format_args!("{:#06x}", entry.device_address()),
                name = entry.name(),
                phase = ?slot,
                %err,
                "SyncManager watchdog probe write failed; retrying"
            );
        }) else {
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
                apply_watchdog_revert(entry);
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
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let current = *slot;
        let Ok(raw_status) = res else {
            maybe_retry_timed_out_preop_ack(slot, entry, now);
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
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let Ok(code) = res.inspect_err(|err| {
            tracing::warn!(
                device_address = format_args!("{:#06x}", entry.device_address()),
                name = entry.name(),
                %err,
                "failed to read AL status code during watchdog probe; retrying"
            );
        }) else {
            return;
        };

        if code == AlStatusCode::InvalidWatchdogConfiguration
            && !entry.is_reverted()
            && entry.original_ticks().is_some()
        {
            *slot = WatchdogProbeSlot::NeedPreOpAck;
        } else {
            // Non-0x001F AL error (or 0x001F persisted after factory restore): stop probing so
            // `group.into_safe_op` reports the real AL error.
            *slot = WatchdogProbeSlot::Settled;
        }
    }

    fn log_unsettled(&self, configured: &[ConfiguredWatchdog]) {
        for (slot, entry) in self.slots.iter().zip(configured.iter()) {
            if matches!(slot, WatchdogProbeSlot::Settled) {
                continue;
            }
            tracing::warn!(
                device_address = format_args!("{:#06x}", entry.device_address()),
                name = entry.name(),
                phase = ?slot,
                reverted = entry.is_reverted(),
                "SyncManager watchdog SafeOp probe timed out before subdevice settled"
            );
        }
    }
}

fn apply_watchdog_revert(entry: &mut ConfiguredWatchdog) {
    let Some(summary) = entry.mark_reverted() else {
        return;
    };
    tracing::warn!(
        device_address = format_args!("{:#06x}", entry.device_address()),
        name = entry.name(),
        requested_ms = summary.requested_ms,
        restored_ticks = summary.restored_ticks,
        restored_ms = summary.restored_ms,
        "subdevice rejected raised SyncManager watchdog with 0x001F; restored factory register value"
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
            let res = rt
                .block_on(
                    Command::fpwr(address, RegisterAddress::SyncManagerWatchdog.into())
                        .send_receive::<u16>(maindevice, ticks),
                )
                .map(|_| ());
            WatchdogProbeIoResult::Write(res)
        }
    }
}

pub(crate) fn classify_watchdog_divider_read(
    result: Result<u16, Error>,
) -> Result<u16, ChannelError> {
    result.or_else(|err| {
        if matches!(err, Error::WorkingCounter { .. }) {
            // ESCs that do not expose 0x0400 answer with WKC=0; fall back to ETG.1000.4 default.
            Ok(DEFAULT_WATCHDOG_DIVIDER)
        } else {
            Err(err.into())
        }
    })
}

pub(crate) fn classify_watchdog_register_result<T>(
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

pub(crate) fn compute_sync_manager_watchdog_ticks(
    duration: Duration,
    watchdog_divider: u16,
) -> u16 {
    if duration.is_zero() {
        return 0;
    }
    // ETG.1000.4 section 6.3: one watchdog tick is (wdiv + 2) * 40 ns at the 25 MHz ESC clock.
    let tick_ns = (u128::from(watchdog_divider) + 2) * 40;
    let ticks = (duration.as_nanos() + tick_ns / 2) / tick_ns;
    ticks.clamp(1, u128::from(u16::MAX)) as u16
}

pub(crate) fn watchdog_ticks_to_duration(ticks: u16, watchdog_divider: u16) -> Duration {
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
    use super::WatchdogRegisterAccess;
    use super::classify_watchdog_divider_read;
    use super::classify_watchdog_register_result;
    use super::compute_effective_stale_threshold;
    use super::compute_sync_manager_watchdog_ticks;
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

    #[test]
    fn compute_sync_manager_watchdog_ticks_matches_etg1000_formula_and_bounds() {
        assert_eq!(
            compute_sync_manager_watchdog_ticks(
                Duration::from_millis(100),
                DEFAULT_WATCHDOG_DIVIDER
            ),
            1000
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(
                Duration::from_millis(400),
                DEFAULT_WATCHDOG_DIVIDER
            ),
            4000
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::from_millis(400), 1248),
            8000
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::from_nanos(1), DEFAULT_WATCHDOG_DIVIDER),
            1
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::from_secs(60), DEFAULT_WATCHDOG_DIVIDER),
            u16::MAX
        );
        assert_eq!(
            compute_sync_manager_watchdog_ticks(Duration::ZERO, DEFAULT_WATCHDOG_DIVIDER),
            0
        );
    }

    #[test]
    fn watchdog_ticks_to_duration_inverts_etg1000_formula() {
        assert_eq!(
            watchdog_ticks_to_duration(1000, DEFAULT_WATCHDOG_DIVIDER),
            Duration::from_millis(100)
        );
        assert_eq!(
            watchdog_ticks_to_duration(3000, DEFAULT_WATCHDOG_DIVIDER),
            Duration::from_millis(300)
        );
        assert_eq!(
            watchdog_ticks_to_duration(4000, DEFAULT_WATCHDOG_DIVIDER),
            Duration::from_millis(400)
        );
        assert_eq!(
            watchdog_ticks_to_duration(8000, 1248),
            Duration::from_millis(400)
        );
        assert_eq!(
            watchdog_ticks_to_duration(0, DEFAULT_WATCHDOG_DIVIDER),
            Duration::ZERO
        );
    }

    #[test]
    fn classify_watchdog_divider_read_falls_back_on_wkc_only_and_propagates_transport_errors() {
        assert_eq!(
            classify_watchdog_divider_read(Ok(1248)).expect("valid divider read must succeed"),
            1248
        );
        assert_eq!(
            classify_watchdog_divider_read(Err(Error::WorkingCounter {
                expected: 1,
                received: 0,
            }))
            .expect("WKC=0 divider read must fall back to ETG.1000.4 default"),
            DEFAULT_WATCHDOG_DIVIDER
        );
        assert!(classify_watchdog_divider_read(Err(Error::Timeout(TimeoutError::Pdu))).is_err());
    }

    #[test]
    fn classify_watchdog_register_result_distinguishes_value_unsupported_and_transport_error() {
        assert_eq!(
            classify_watchdog_register_result(Ok(1000u16))
                .expect("valid register read must return Value"),
            WatchdogRegisterAccess::Value(1000)
        );
        assert_eq!(
            classify_watchdog_register_result::<u16>(Err(Error::WorkingCounter {
                expected: 1,
                received: 0,
            }))
            .expect("WKC=0 register access must return Unsupported"),
            WatchdogRegisterAccess::Unsupported
        );
        assert!(
            classify_watchdog_register_result::<u16>(Err(Error::Timeout(TimeoutError::Pdu)))
                .is_err()
        );
    }

    #[test]
    fn configured_watchdog_clamps_effective_duration_and_preserves_original_ticks_on_reconfig() {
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

        let mut configured = Vec::new();
        let mut explicit = Vec::new();
        ConfiguredWatchdog::record_explicit_override(
            &mut configured,
            &mut explicit,
            make_entry(0x1002, Some(1000), 4000),
        );
        assert_eq!(explicit, vec![0x1002]);
        assert!(configured[0].needs_probe());

        // Re-applying 400 ms reads 4000 from 0x0420 on the wire, but changed must compare against
        // preserved original factory ticks (1000), keeping needs_probe() == true.
        ConfiguredWatchdog::record_explicit_override(
            &mut configured,
            &mut explicit,
            make_entry(0x1002, Some(4000), 4000),
        );
        assert_eq!(configured.len(), 1);
        assert_eq!(explicit, vec![0x1002]);
        assert_eq!(configured[0].original_ticks(), Some(1000));
        assert!(configured[0].needs_probe());

        // Re-applying factory 100 ms (1000 ticks) matches preserved original_ticks -> changed = false.
        ConfiguredWatchdog::record_explicit_override(
            &mut configured,
            &mut explicit,
            make_entry(0x1002, Some(4000), 1000),
        );
        assert!(!configured[0].needs_probe());
        assert_eq!(
            configured[0].active_effective_duration(),
            Some(Duration::from_millis(100))
        );

        // Unreadable (None) and disabled (Some(0)) are distinct and neither triggers 0x001F revert.
        let unreadable = make_entry(0x1003, None, 4000);
        let disabled = make_entry(0x1004, Some(0), 4000);
        assert_eq!(unreadable.original_ticks(), None);
        assert_eq!(disabled.original_ticks(), Some(0));
        assert!(!unreadable.needs_probe());
        assert!(!disabled.needs_probe());
    }

    #[test]
    fn compute_effective_stale_threshold_enforces_complete_bus_coverage_and_100ms_floor() {
        let accepted = make_entry(0x1001, Some(1000), 4000);
        let accepted_two = make_entry(0x1002, Some(1000), 4000);
        let mut reverted_300 = make_entry(0x1002, Some(3000), 4000);
        reverted_300
            .mark_reverted()
            .expect("entry with factory ticks must revert");
        let mut reverted_100 = make_entry(0x1002, Some(1000), 4000);
        reverted_100
            .mark_reverted()
            .expect("entry with factory ticks must revert");
        let mut reverted_50 = make_entry(0x1001, Some(500), 4000);
        reverted_50
            .mark_reverted()
            .expect("entry with factory ticks must revert");

        // Mixed bus with Partial coverage must remain capped at 100 ms even when entries are 400 ms.
        assert_eq!(
            compute_effective_stale_threshold(
                std::slice::from_ref(&accepted),
                WatchdogBusCoverage::Partial,
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );

        assert_eq!(
            compute_effective_stale_threshold(
                &[accepted.clone(), accepted_two],
                WatchdogBusCoverage::Complete,
                Duration::from_millis(100),
            ),
            Duration::from_millis(400)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[accepted.clone(), reverted_300],
                WatchdogBusCoverage::Complete,
                Duration::from_millis(100),
            ),
            Duration::from_millis(300)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[accepted, reverted_100],
                WatchdogBusCoverage::Complete,
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[reverted_50],
                WatchdogBusCoverage::Complete,
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );
        assert_eq!(
            compute_effective_stale_threshold(
                &[],
                WatchdogBusCoverage::Complete,
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn unsettled_watchdog_probe_timeout_downgrades_coverage_and_caps_stale_threshold_to_100ms() {
        let mut entries = [
            make_entry(0x1001, Some(1000), 4000),
            make_entry(0x1002, Some(1000), 4000),
        ];
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();

        // Slot 0 accepts 400 ms and settles; slot 1 reaches 0x0420 restore whose reply drops.
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0004)),
            t0,
        );
        probe.apply_result(1, &mut entries[1], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t0,
        );
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        probe.apply_result(1, &mut entries[1], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::Status(Ok(0x0002)),
            t0,
        );
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::Write(Err(Error::Timeout(TimeoutError::Pdu))),
            t0,
        );

        let outcome = probe.finish(&entries);
        assert_eq!(outcome, WatchdogProbeOutcome::TimedOut);
        assert!(!entries[1].is_reverted());

        let coverage = WatchdogBusCoverage::Complete.after_probe(outcome);
        assert_eq!(coverage, WatchdogBusCoverage::Partial);
        assert_eq!(
            compute_effective_stale_threshold(&entries, coverage, Duration::from_millis(100)),
            Duration::from_millis(100)
        );

        // Once slot 1 confirms restore and enters SafeOp, AllSettled preserves Complete coverage.
        probe.apply_result(1, &mut entries[1], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(1, &mut entries[1], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::Status(Ok(0x0004)),
            t0,
        );
        assert_eq!(probe.finish(&entries), WatchdogProbeOutcome::AllSettled);
        assert_eq!(
            WatchdogBusCoverage::Complete.after_probe(WatchdogProbeOutcome::AllSettled),
            WatchdogBusCoverage::Complete
        );
        assert_eq!(
            WatchdogBusCoverage::Partial.after_probe(WatchdogProbeOutcome::AllSettled),
            WatchdogBusCoverage::Partial
        );
    }

    #[test]
    fn watchdog_probe_retries_wkc_and_write_errors_and_only_marks_reverted_after_confirmed_restore()
    {
        let mut entries = [make_entry(0x1001, Some(1000), 4000)];
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();
        let wkc_err = || Error::WorkingCounter {
            expected: 1,
            received: 0,
        };

        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_SAFEOP,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Err(wkc_err())),
            t0,
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_SAFEOP,
            })
        );
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);

        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::ReadAlStatus { address: 0x1001 })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t0,
        );

        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::ReadAlStatusCode { address: 0x1001 })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Err(wkc_err())),
            t0,
        );
        assert!(probe.has_pending());
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::ReadAlStatusCode { address: 0x1001 })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Err(Error::Timeout(TimeoutError::Pdu))),
            t0,
        );
        assert!(probe.has_pending());

        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_PREOP_ACK,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Err(wkc_err())),
            t0,
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_PREOP_ACK,
            })
        );
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);

        // Latched error past ACK timeout re-sends PreOp ACK instead of writing 0x0420.
        let t_ack_timeout = t0 + SAFEOP_WATCHDOG_ACK_TIMEOUT;
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t_ack_timeout,
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_PREOP_ACK,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_ack_timeout,
        );

        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0002)),
            t_ack_timeout + Duration::from_millis(10),
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteWatchdogTicks {
                address: 0x1001,
                ticks: 1000,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Err(wkc_err())),
            t_ack_timeout + Duration::from_millis(20),
        );
        assert!(!entries[0].is_reverted());
        assert_eq!(
            entries[0].active_effective_duration(),
            Some(Duration::from_millis(400))
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteWatchdogTicks {
                address: 0x1001,
                ticks: 1000,
            })
        );

        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_ack_timeout + Duration::from_millis(30),
        );
        assert!(entries[0].is_reverted());
        assert_eq!(
            entries[0].active_effective_duration(),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_SAFEOP,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_ack_timeout + Duration::from_millis(40),
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0004)),
            t_ack_timeout + Duration::from_millis(50),
        );
        assert!(!probe.has_pending());
        assert_eq!(probe.finish(&entries), WatchdogProbeOutcome::AllSettled);
    }

    #[test]
    fn waiting_preop_ack_requires_confirmed_preop_state_without_error_flag() {
        let mut entries = [make_entry(0x1001, Some(1000), 4000)];
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();

        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0012)),
            t0,
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        probe.apply_result(0, &mut entries[0], WatchdogProbeIoResult::Write(Ok(())), t0);

        // 0x0000 (invalid/None) and 0x0001 (Init) without error flag must not trigger 0x0420 write.
        for non_preop_status in [0x0000u16, 0x0001u16] {
            probe.apply_result(
                0,
                &mut entries[0],
                WatchdogProbeIoResult::Status(Ok(non_preop_status)),
                t0 + Duration::from_millis(10),
            );
            assert_eq!(
                probe.next_op(0, &entries[0]),
                Some(WatchdogProbeOp::ReadAlStatus { address: 0x1001 })
            );
        }

        // Remaining in Init past ACK timeout retries PreOp ACK.
        let t_timeout = t0 + SAFEOP_WATCHDOG_ACK_TIMEOUT;
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0001)),
            t_timeout,
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteAlControl {
                address: 0x1001,
                value: AL_CONTROL_PREOP_ACK,
            })
        );
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Write(Ok(())),
            t_timeout,
        );

        // Confirmed PreOp without error flag (0x0002) advances to 0x0420 factory restore.
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::Status(Ok(0x0002)),
            t_timeout + Duration::from_millis(10),
        );
        assert_eq!(
            probe.next_op(0, &entries[0]),
            Some(WatchdogProbeOp::WriteWatchdogTicks {
                address: 0x1001,
                ticks: 1000,
            })
        );
    }

    #[test]
    fn watchdog_probe_settles_immediately_on_non_001f_or_repeated_001f_after_restore() {
        let mut entries = [
            make_entry(0x1001, Some(1000), 4000),
            make_entry(0x1002, Some(1000), 4000),
        ];
        entries[1]
            .mark_reverted()
            .expect("entry with factory ticks must revert");
        let mut probe = WatchdogProbeState::new(&entries);
        let t0 = Instant::now();

        for (idx, entry) in entries.iter_mut().enumerate() {
            probe.apply_result(idx, entry, WatchdogProbeIoResult::Write(Ok(())), t0);
            probe.apply_result(idx, entry, WatchdogProbeIoResult::Status(Ok(0x0012)), t0);
        }

        // Non-0x001F error settles so group.into_safe_op surfaces it.
        probe.apply_result(
            0,
            &mut entries[0],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidDcSyncConfiguration)),
            t0,
        );
        assert!(!entries[0].is_reverted());

        // Already-reverted entry hitting 0x001F again settles without looping.
        probe.apply_result(
            1,
            &mut entries[1],
            WatchdogProbeIoResult::StatusCode(Ok(AlStatusCode::InvalidWatchdogConfiguration)),
            t0,
        );
        assert!(!probe.has_pending());
    }
}
