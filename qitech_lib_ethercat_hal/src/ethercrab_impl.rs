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

pub fn set_sync_manager_watchdog(
    group: &SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN>,
    maindevice: &MainDevice,
    device_address: u16,
    duration: Duration,
) -> Result<(), ChannelError> {
    let rt = get_async_runtime();
    rt.block_on(async {
        for subdevice in group.iter(maindevice) {
            if subdevice.configured_address() == device_address {
                let divider_res = subdevice
                    .register_read::<u16>(ethercrab::RegisterAddress::WatchdogDivider)
                    .await;
                let divider = classify_watchdog_divider_read(divider_res)?;
                let ticks = compute_sync_manager_watchdog_ticks(duration, divider);
                subdevice
                    .register_write::<u16>(ethercrab::RegisterAddress::SyncManagerWatchdog, ticks)
                    .await?;
                tracing::debug!(
                    device_address = format_args!("{device_address:#06x}"),
                    watchdog_divider = divider,
                    watchdog_ticks = ticks,
                    duration_ms = duration.as_millis() as u64,
                    "configured SyncManager watchdog"
                );
                return Ok(());
            }
        }
        Err(ChannelError::UnknownSubdevice(device_address))
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_WATCHDOG_DIVIDER, classify_watchdog_divider_read,
        compute_sync_manager_watchdog_ticks,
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
}
