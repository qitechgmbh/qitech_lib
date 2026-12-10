use crate::{
    ChannelError, MAX_SUBDEVICES, PDI_LEN, get_async_runtime,
    sdo::{SdoReadRequest, SdoRequest, SdoType},
};
use ethercrab::{DcSync, EtherCrabWireRead, EtherCrabWireSized, MainDevice, SubDeviceGroup};
use std::time::Duration;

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
            let res: Result<T, ethercrab::error::Error> =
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfiguredWatchdog {
    pub(crate) device_address: u16,
    pub(crate) name: String,
    pub(crate) divider: u16,
    pub(crate) original_ticks: u16,
    pub(crate) effective_duration: Duration,
    /// True if `0x0420` was raised above `original_ticks` and may be reverted on `0x001F`.
    pub(crate) changed: bool,
    pub(crate) reverted: bool,
}

pub(crate) fn classify_watchdog_divider_read(
    result: Result<u16, ethercrab::error::Error>,
) -> Result<u16, ChannelError> {
    match result {
        Ok(divider) => Ok(divider),
        // ESCs that do not expose 0x0400 answer with WorkingCounter=0; fall back to standard divider.
        Err(ethercrab::error::Error::WorkingCounter { .. }) => Ok(DEFAULT_WATCHDOG_DIVIDER),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn classify_watchdog_register_result<T>(
    result: Result<T, ethercrab::error::Error>,
) -> Result<Option<T>, ChannelError> {
    match result {
        Ok(value) => Ok(Some(value)),
        // Subdevices without an accessible 0x0420 register answer with WorkingCounter=0.
        Err(ethercrab::error::Error::WorkingCounter { .. }) => Ok(None),
        Err(err) => Err(err.into()),
    }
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

/// Computes `op_mask_stale_threshold` as the minimum effective watchdog across all active
/// subdevices (floored at [`crate::op_cycle::OP_MASK_STALE_THRESHOLD`]).
pub(crate) fn compute_effective_stale_threshold(
    configured: &[ConfiguredWatchdog],
    fallback_threshold: Duration,
) -> Duration {
    let floor = crate::op_cycle::OP_MASK_STALE_THRESHOLD;
    let min_active = configured
        .iter()
        .map(|entry| entry.effective_duration)
        .filter(|dur| !dur.is_zero())
        .min();
    min_active.unwrap_or(fallback_threshold).max(floor)
}

pub(crate) fn set_sync_manager_watchdog_tracked(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: u16,
    duration: Duration,
) -> Result<ConfiguredWatchdog, ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        for subdevice in group.iter(maindevice) {
            if subdevice.configured_address() == device_address {
                let divider_res = subdevice
                    .register_read::<u16>(ethercrab::RegisterAddress::WatchdogDivider)
                    .await;
                let divider = classify_watchdog_divider_read(divider_res)?;
                let original_ticks = classify_watchdog_register_result(
                    subdevice
                        .register_read::<u16>(ethercrab::RegisterAddress::SyncManagerWatchdog)
                        .await,
                )?
                .unwrap_or(0);
                let ticks = compute_sync_manager_watchdog_ticks(duration, divider);
                subdevice
                    .register_write::<u16>(ethercrab::RegisterAddress::SyncManagerWatchdog, ticks)
                    .await?;
                tracing::debug!(
                    device_address = format_args!("{device_address:#06x}"),
                    watchdog_divider = divider,
                    original_ticks,
                    watchdog_ticks = ticks,
                    duration_ms = duration.as_millis() as u64,
                    "configured SyncManager watchdog"
                );
                return Ok(ConfiguredWatchdog {
                    device_address,
                    name: subdevice.name().to_string(),
                    divider,
                    original_ticks,
                    effective_duration: duration,
                    changed: original_ticks > 0 && ticks != original_ticks,
                    reverted: false,
                });
            }
        }
        Err(ChannelError::UnknownSubdevice(device_address))
    })
}

/// Applies `target_duration` to every subdevice without an explicit override whose factory
/// SyncManager watchdog (`0x0420`) is active (`> 0`) and shorter than `target_duration`.
/// Subdevices without an accessible `0x0420` register (`WorkingCounter`) are skipped cleanly.
pub(crate) fn apply_default_sync_manager_watchdogs(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    target_duration: Duration,
    explicit_addresses: &[u16],
) -> Result<Vec<ConfiguredWatchdog>, ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        let mut tracked = Vec::new();
        for subdevice in group.iter(maindevice) {
            let device_address = subdevice.configured_address();
            if explicit_addresses.contains(&device_address) {
                continue;
            }

            let divider = classify_watchdog_divider_read(
                subdevice
                    .register_read::<u16>(ethercrab::RegisterAddress::WatchdogDivider)
                    .await,
            )?;
            let Some(original_ticks) = classify_watchdog_register_result(
                subdevice
                    .register_read::<u16>(ethercrab::RegisterAddress::SyncManagerWatchdog)
                    .await,
            )?
            else {
                continue;
            };

            if original_ticks == 0 {
                continue;
            }

            let target_ticks = compute_sync_manager_watchdog_ticks(target_duration, divider);
            if original_ticks >= target_ticks {
                let effective_duration = watchdog_ticks_to_duration(original_ticks, divider);
                tracked.push(ConfiguredWatchdog {
                    device_address,
                    name: subdevice.name().to_string(),
                    divider,
                    original_ticks,
                    effective_duration,
                    changed: false,
                    reverted: false,
                });
                continue;
            }

            let wrote = classify_watchdog_register_result(
                subdevice
                    .register_write::<u16>(
                        ethercrab::RegisterAddress::SyncManagerWatchdog,
                        target_ticks,
                    )
                    .await,
            )?;
            if wrote.is_none() {
                let effective_duration = watchdog_ticks_to_duration(original_ticks, divider);
                tracked.push(ConfiguredWatchdog {
                    device_address,
                    name: subdevice.name().to_string(),
                    divider,
                    original_ticks,
                    effective_duration,
                    changed: false,
                    reverted: false,
                });
                continue;
            }

            tracing::debug!(
                device_address = format_args!("{device_address:#06x}"),
                name = subdevice.name(),
                watchdog_divider = divider,
                original_ticks,
                watchdog_ticks = target_ticks,
                duration_ms = target_duration.as_millis() as u64,
                "applied default SyncManager watchdog"
            );

            tracked.push(ConfiguredWatchdog {
                device_address,
                name: subdevice.name().to_string(),
                divider,
                original_ticks,
                effective_duration: target_duration,
                changed: true,
                reverted: false,
            });
        }
        Ok(tracked)
    })
}

/// Probes `PreOp+PDI -> SafeOp` on subdevices whose SyncManager watchdog was raised before
/// calling `group.into_safe_op()`. Any subdevice rejecting the raised value with AL status
/// `0x001F` (`InvalidWatchdogConfiguration`) is acknowledged, restored to its previously read
/// factory `0x0420` register value, and re-requested into `SafeOp` without stalling the 20 s
/// group transition timeout.
pub(crate) async fn probe_safeop_with_watchdog_fallback(
    maindevice: &MainDevice<'_>,
    configured: &mut [ConfiguredWatchdog],
) {
    let any_changed = configured.iter().any(|entry| entry.changed);
    if !any_changed {
        return;
    }

    for entry in configured.iter() {
        if entry.changed {
            let _ = ethercrab::Command::fpwr(
                entry.device_address,
                ethercrab::RegisterAddress::AlControl.into(),
            )
            .send(maindevice, AL_CONTROL_SAFEOP)
            .await;
        }
    }

    let mut settled = vec![false; configured.len()];
    for (idx, entry) in configured.iter().enumerate() {
        if !entry.changed {
            settled[idx] = true;
        }
    }

    let started = std::time::Instant::now();
    while started.elapsed() < SAFEOP_WATCHDOG_PROBE_TIMEOUT && settled.iter().any(|done| !*done) {
        for (idx, entry) in configured.iter_mut().enumerate() {
            if settled[idx] {
                continue;
            }

            let Ok(raw_status) = ethercrab::Command::fprd(
                entry.device_address,
                ethercrab::RegisterAddress::AlStatus.into(),
            )
            .receive::<u16>(maindevice)
            .await
            else {
                continue;
            };

            let (state, error_flag) = crate::al_diagnostics::decode_al_status(raw_status);
            if state == Some(ethercrab::SubDeviceState::SafeOp) && !error_flag {
                settled[idx] = true;
                continue;
            }

            if !error_flag {
                continue;
            }

            let code = ethercrab::Command::fprd(
                entry.device_address,
                ethercrab::RegisterAddress::AlStatusCode.into(),
            )
            .ignore_wkc()
            .receive::<ethercrab::AlStatusCode>(maindevice)
            .await
            .ok();

            if code == Some(ethercrab::AlStatusCode::InvalidWatchdogConfiguration)
                && !entry.reverted
            {
                let _ = ethercrab::Command::fpwr(
                    entry.device_address,
                    ethercrab::RegisterAddress::AlControl.into(),
                )
                .send(maindevice, AL_CONTROL_PREOP_ACK)
                .await;

                let ack_started = std::time::Instant::now();
                while ack_started.elapsed() < SAFEOP_WATCHDOG_ACK_TIMEOUT {
                    if let Ok(ack_status) = ethercrab::Command::fprd(
                        entry.device_address,
                        ethercrab::RegisterAddress::AlStatus.into(),
                    )
                    .receive::<u16>(maindevice)
                    .await
                    {
                        let (_, still_err) = crate::al_diagnostics::decode_al_status(ack_status);
                        if !still_err {
                            break;
                        }
                    }
                    std::thread::sleep(SAFEOP_WATCHDOG_POLL_INTERVAL);
                }

                let _ = ethercrab::Command::fpwr(
                    entry.device_address,
                    ethercrab::RegisterAddress::SyncManagerWatchdog.into(),
                )
                .send(maindevice, entry.original_ticks)
                .await;

                let requested_ms = entry.effective_duration.as_millis() as u64;
                let restored_duration =
                    watchdog_ticks_to_duration(entry.original_ticks, entry.divider);
                entry.effective_duration = restored_duration;
                entry.reverted = true;

                tracing::warn!(
                    device_address = format_args!("{:#06x}", entry.device_address),
                    name = entry.name.as_str(),
                    requested_ms,
                    restored_ticks = entry.original_ticks,
                    restored_ms = restored_duration.as_millis() as u64,
                    "subdevice rejected raised SyncManager watchdog with 0x001F; restored factory register value"
                );

                let _ = ethercrab::Command::fpwr(
                    entry.device_address,
                    ethercrab::RegisterAddress::AlControl.into(),
                )
                .send(maindevice, AL_CONTROL_SAFEOP)
                .await;
            } else {
                // Non-0x001F AL error: stop probing this device so `group.into_safe_op` reports it.
                settled[idx] = true;
            }
        }

        if settled.iter().any(|done| !*done) {
            std::thread::sleep(SAFEOP_WATCHDOG_POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConfiguredWatchdog, DEFAULT_WATCHDOG_DIVIDER, classify_watchdog_divider_read,
        classify_watchdog_register_result, compute_effective_stale_threshold,
        compute_sync_manager_watchdog_ticks, watchdog_ticks_to_duration,
    };
    use ethercrab::error::{Error, TimeoutError};
    use std::time::Duration;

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
        assert_eq!(classify_watchdog_divider_read(Ok(1248)).unwrap(), 1248);
        assert_eq!(
            classify_watchdog_divider_read(Err(Error::WorkingCounter {
                expected: 1,
                received: 0,
            }))
            .unwrap(),
            DEFAULT_WATCHDOG_DIVIDER
        );
        assert!(classify_watchdog_divider_read(Err(Error::Timeout(TimeoutError::Pdu))).is_err());
    }

    #[test]
    fn classify_watchdog_register_result_skips_wkc_and_propagates_transport_errors() {
        assert_eq!(
            classify_watchdog_register_result(Ok(1000u16)).unwrap(),
            Some(1000)
        );
        assert_eq!(
            classify_watchdog_register_result::<u16>(Err(Error::WorkingCounter {
                expected: 1,
                received: 0,
            }))
            .unwrap(),
            None
        );
        assert!(
            classify_watchdog_register_result::<u16>(Err(Error::Timeout(TimeoutError::Pdu)))
                .is_err()
        );
    }

    #[test]
    fn compute_effective_stale_threshold_uses_minimum_active_watchdog_and_respects_100ms_floor() {
        let entry = |addr: u16, dur_ms: u64, reverted: bool| ConfiguredWatchdog {
            device_address: addr,
            name: format!("dev-{addr:#x}"),
            divider: DEFAULT_WATCHDOG_DIVIDER,
            original_ticks: 1000,
            effective_duration: Duration::from_millis(dur_ms),
            changed: true,
            reverted,
        };

        // All terminals accepted 400 ms -> threshold is 400 ms.
        assert_eq!(
            compute_effective_stale_threshold(
                &[entry(0x1001, 400, false), entry(0x1002, 400, false)],
                Duration::from_millis(100),
            ),
            Duration::from_millis(400)
        );

        // One terminal reverted to its 300 ms factory default -> threshold becomes 300 ms.
        assert_eq!(
            compute_effective_stale_threshold(
                &[entry(0x1001, 400, false), entry(0x1002, 300, true)],
                Duration::from_millis(100),
            ),
            Duration::from_millis(300)
        );

        // One terminal reverted to 100 ms -> threshold becomes 100 ms.
        assert_eq!(
            compute_effective_stale_threshold(
                &[entry(0x1001, 400, false), entry(0x1002, 100, true)],
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );

        // Factory value below 100 ms still respects the 100 ms floor.
        assert_eq!(
            compute_effective_stale_threshold(
                &[entry(0x1001, 50, true)],
                Duration::from_millis(100),
            ),
            Duration::from_millis(100)
        );

        // Empty list falls back to existing threshold (floored at 100 ms).
        assert_eq!(
            compute_effective_stale_threshold(&[], Duration::from_millis(100)),
            Duration::from_millis(100)
        );
    }
}
