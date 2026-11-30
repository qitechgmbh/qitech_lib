use crate::al_diagnostics::{SubDeviceAlStatus, fallback_addresses, read_al_statuses};
use crate::sdo::{EthercatSdoBytes, SdoType};
use crate::{
    ChannelError, DcConfiguration, EthercatErr, EthercatMaster, MAX_SUBDEVICES, MasterTxRxConfig,
    MetaSubdevice, PDI_LEN, PDU_STORAGE, RtOptimizationConfig, TxRxResult, get_async_runtime,
    set_current_thread_rt_priority,
};
use ethercrab::std::ethercat_now;
use ethercrab::subdevice_group::{HasDc, NoDc, Op, PreOp, PreOpPdi, SafeOp};
use ethercrab::{
    Command, DcSync, DefaultLock, MainDevice, MainDeviceConfig, RegisterAddress, RetryBehaviour,
    SubDevice, SubDeviceGroup, SubDeviceRef, Timeouts,
};
use spin_sleep::SpinSleeper;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use ta::{Next, indicators::ExponentialMovingAverage};

type PreOpGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, DefaultLock, PreOp, NoDc>;
type PreOpPdiGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, DefaultLock, PreOpPdi, NoDc>;
type PreOpPdiDcGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, DefaultLock, PreOpPdi, HasDc>;
type SafeOpGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, DefaultLock, SafeOp, HasDc>;
type OpGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, DefaultLock, Op, HasDc>;

// Gains of the PI controller that keeps the OP cycle in step with the DC reference clock
const PGAIN: f64 = 0.01;
const IGAIN: f64 = 0.00002;

/// The subdevice group in whichever typestate it is in. ethercrab transitions consume the group,
/// so a failed transition leaves `None`.
#[derive(Default)]
enum Group {
    #[default]
    None,
    PreOp(PreOpGroup),
    PreOpPdi(PreOpPdiGroup),
    PreOpPdiDc(PreOpPdiDcGroup),
    SafeOp(SafeOpGroup),
    Op(OpGroup),
}

/// [`EthercatMaster`] on ethercrab. `init` starts ethercrab's TX/RX thread, which uses the
/// static PDU storage, so there can only be one per process.
pub struct EtherCrabMaster {
    /// For the TX/RX thread
    rt_config: Option<RtOptimizationConfig>,
    tx_rx_config: MasterTxRxConfig,
    /// Set by `init`. Taken once it has stopped and the reason is reported.
    tx_rx_thread: Option<JoinHandle<Result<(), String>>>,
    maindevice: Option<MainDevice<'static>>,
    group: Group,
    /// Filled in `init`, the process image ranges (in bits) in `into_pre_op_pdi`
    subdevices: Vec<MetaSubdevice>,
    cycle_time: Duration,
    /// Integral part of the PI controller in OP
    integral: i64,
}

impl EtherCrabMaster {
    pub fn new(rt_config: Option<RtOptimizationConfig>, tx_rx_config: MasterTxRxConfig) -> Self {
        Self {
            rt_config,
            tx_rx_config,
            tx_rx_thread: None,
            maindevice: None,
            group: Group::None,
            subdevices: Vec::new(),
            cycle_time: Duration::from_millis(1),
            integral: 0,
        }
    }

    /// The PreOp group, for requests that configure subdevices.
    fn preop(
        &mut self,
        operation: &'static str,
    ) -> Result<(&MainDevice<'static>, &mut PreOpGroup), ChannelError> {
        match (&self.maindevice, &mut self.group) {
            (Some(maindevice), Group::PreOp(group)) => Ok((maindevice, group)),
            _ => Err(ChannelError::WrongState(operation)),
        }
    }

    fn preop_subdevice(
        &mut self,
        operation: &'static str,
        device_address: u16,
    ) -> Result<SubDeviceRef<'_, &SubDevice>, ChannelError> {
        let (maindevice, group) = self.preop(operation)?;
        group
            .iter(maindevice)
            .find(|subdevice| subdevice.configured_address() == device_address)
            .ok_or(ChannelError::UnknownSubdevice(device_address))
    }

    fn preop_subdevice_mut(
        &mut self,
        operation: &'static str,
        device_address: u16,
    ) -> Result<SubDeviceRef<'_, &mut SubDevice>, ChannelError> {
        let (maindevice, group) = self.preop(operation)?;
        group
            .iter_mut(maindevice)
            .find(|subdevice| subdevice.configured_address() == device_address)
            .ok_or(ChannelError::UnknownSubdevice(device_address))
    }

    /// Why the TX/RX thread stopped, if it has. Joins it, so this returns the reason once.
    fn take_tx_rx_thread_exit(&mut self) -> Option<String> {
        if !self.tx_rx_thread.as_ref()?.is_finished() {
            return None;
        }
        let reason = match self.tx_rx_thread.take()?.join() {
            Ok(Ok(())) => "TX/RX task exited".to_string(),
            Ok(Err(reason)) => reason,
            Err(payload) => format!(
                "TX/RX thread panicked: {}",
                crate::controller::panic_message(payload.as_ref())
            ),
        };
        Some(reason)
    }

    /// How long to wait for the next cycle in OP. A PI controller moves the cycle so the frame
    /// goes out half a cycle after SYNC0.
    fn op_cycle_wait(&mut self, cycle_start: Instant, dc_system_time: u64) -> Duration {
        let cycle_time_ns = self.cycle_time.as_nanos() as i64;
        let sync_offset_ns = cycle_time_ns / 2;
        let mut delta = (dc_system_time as i64 - sync_offset_ns) % cycle_time_ns;
        if delta > cycle_time_ns / 2 {
            delta -= cycle_time_ns;
        }
        let error = -delta;
        self.integral += error;
        let offset = (error as f64 * PGAIN + self.integral as f64 * IGAIN) as i64;
        let next_cycle = cycle_start
            + Duration::from_nanos(
                (cycle_time_ns + offset.clamp(-cycle_time_ns, cycle_time_ns)) as u64,
            );
        next_cycle.saturating_duration_since(Instant::now())
    }
}

fn start_tx_rx_thread(
    interface: String,
    opt: Option<RtOptimizationConfig>,
    tx_rx_config: MasterTxRxConfig,
) -> Result<(MainDevice<'static>, JoinHandle<Result<(), String>>), EthercatErr> {
    let (pdu_tx, pdu_rx, pdu) = PDU_STORAGE
        .try_split()
        .map_err(|()| EthercatErr::PduStorageInUse)?;

    let tx_rx_thread = std::thread::Builder::new()
        .name("EthercatTxRxThread".to_owned())
        .spawn(move || {
            if let Some(opt) = opt {
                let id = core_affinity::CoreId {
                    id: opt.ethercat_io_thread_core,
                };
                set_current_thread_rt_priority(opt.ethercat_io_thread_priority as i32);
                core_affinity::set_for_current(id);
                #[cfg(target_os = "linux")]
                if let Some(irq_core) = opt.pin_irq_core {
                    use qitech_lib_common::set_irq_affinity;
                    if let Err(e) = set_irq_affinity(&interface, irq_core as u32) {
                        tracing::warn!("set_irq_affinity failed, performance may be degraded: {e}");
                    }
                }
            }

            match tx_rx_config {
                #[cfg(target_os = "linux")]
                MasterTxRxConfig::TxRxIoUring => {
                    ethercrab::std::tx_rx_task_io_uring(&interface, pdu_tx, pdu_rx)
                        .map(|_| ())
                        .map_err(|e| format!("TX/RX task (io_uring) failed: {e}"))
                }
                // smol::block_on drives the async-io reactor the socket is registered with
                _ => smol::block_on(async {
                    let task = ethercrab::std::tx_rx_task(&interface, pdu_tx, pdu_rx)
                        .map_err(|e| format!("Failed to create TX/RX task: {e}"))?;
                    task.await
                        .map(|_| ())
                        .map_err(|e| format!("TX/RX task failed: {e}"))
                }),
            }
        })
        .expect("failed to spawn the EtherCAT TX/RX thread");

    let maindevice = MainDevice::new(
        pdu,
        Timeouts {
            state_transition: Duration::from_millis(20000),
            pdu: Duration::from_micros(30_000),
            eeprom: Duration::from_millis(100),
            wait_loop_delay: Duration::from_millis(0),
            mailbox_echo: Duration::from_millis(100),
            mailbox_response: Duration::from_millis(1000),
        },
        MainDeviceConfig {
            retry_behaviour: RetryBehaviour::Count(0),
            dc_static_sync_iterations: 10_000,
        },
    );
    Ok((maindevice, tx_rx_thread))
}

/// Exchanges frames until the DC system time difference of every subdevice is below
/// `max_deviation_ns`, averaged over 64 samples.
fn dc_static_sync(
    maindevice: &MainDevice<'_>,
    group: &PreOpPdiGroup,
    cycle_time: Duration,
    max_deviation_ns: u32,
) {
    let rt = get_async_runtime();
    let spinner = SpinSleeper::new(200_000);
    let mut last_check = Instant::now();
    let mut averages: Vec<_> = (0..group.len())
        .map(|_| ExponentialMovingAverage::new(64).expect("Should never fail"))
        .collect();

    loop {
        let deadline = Instant::now() + cycle_time;
        let _ = rt.block_on(group.tx_rx_sync_system_time(maindevice));
        if last_check.elapsed() >= Duration::from_millis(25) {
            last_check = Instant::now();
            let mut max_deviation = 0;
            for (subdevice, ema) in group.iter(maindevice).zip(averages.iter_mut()) {
                let diff = match rt.block_on(
                    subdevice.register_read::<u32>(RegisterAddress::DcSystemTimeDifference),
                ) {
                    Ok(value) => {
                        // Bit 31 is the sign, the rest the magnitude
                        let flag = 0b1u32 << 31;
                        if value >= flag {
                            -((value & !flag) as i32)
                        } else {
                            value as i32
                        }
                    }
                    Err(_) => 0,
                };
                max_deviation = max_deviation.max(ema.next(diff as f64).abs() as u32);
            }
            if max_deviation < max_deviation_ns {
                return;
            }
        }
        spinner.sleep_until(deadline);
    }
}

impl EthercatMaster for EtherCrabMaster {
    fn init(&mut self, interface: &str) -> Result<(), EthercatErr> {
        if self.maindevice.is_none() {
            let (maindevice, tx_rx_thread) = start_tx_rx_thread(
                interface.to_owned(),
                self.rt_config.clone(),
                self.tx_rx_config.clone(),
            )?;
            self.maindevice = Some(maindevice);
            self.tx_rx_thread = Some(tx_rx_thread);
        }
        let maindevice = self.maindevice.as_ref().expect("set above");
        let group = get_async_runtime()
            .block_on(maindevice.init_single_group::<MAX_SUBDEVICES, PDI_LEN>(ethercat_now))?;

        self.subdevices = group
            .iter(maindevice)
            .map(|subdevice| {
                let identity = subdevice.identity();
                let mut meta = MetaSubdevice {
                    product_id: identity.product_id,
                    revision: identity.revision,
                    vendor: identity.vendor_id,
                    device_address: subdevice.configured_address(),
                    ..Default::default()
                };
                let name = subdevice.name().as_bytes();
                let len = name.len().min(meta.name.len() - 1);
                meta.name[..len].copy_from_slice(&name[..len]);
                meta
            })
            .collect();
        self.group = Group::PreOp(group);
        Ok(())
    }

    fn into_pre_op_pdi(&mut self, cycle_time: Duration) -> Result<(), EthercatErr> {
        self.cycle_time = cycle_time;
        let Some(maindevice) = &self.maindevice else {
            return Err(EthercatErr::WrongState("into_pre_op_pdi"));
        };
        let group = match std::mem::take(&mut self.group) {
            Group::PreOp(group) => group,
            other => {
                self.group = other;
                return Err(EthercatErr::WrongState("into_pre_op_pdi"));
            }
        };
        let group = get_async_runtime().block_on(group.into_pre_op_pdi(maindevice))?;

        // The inputs and outputs of all subdevices back to back, as bit ranges
        let (mut tx_offset, mut rx_offset) = (0, 0);
        for (meta, subdevice) in self.subdevices.iter_mut().zip(group.iter(maindevice)) {
            let io = subdevice.io_raw();
            meta.start_tx = tx_offset;
            meta.end_tx = tx_offset + io.inputs().len() * 8;
            meta.start_rx = rx_offset;
            meta.end_rx = rx_offset + io.outputs().len() * 8;
            tx_offset = meta.end_tx;
            rx_offset = meta.end_rx;
        }
        self.group = Group::PreOpPdi(group);
        Ok(())
    }

    fn configure_dc_sync(&mut self, config: &DcConfiguration) -> Result<(), EthercatErr> {
        let Some(maindevice) = &self.maindevice else {
            return Err(EthercatErr::WrongState("configure_dc_sync"));
        };
        let group = match std::mem::take(&mut self.group) {
            Group::PreOpPdi(group) => group,
            other => {
                self.group = other;
                return Err(EthercatErr::WrongState("configure_dc_sync"));
            }
        };
        dc_static_sync(
            maindevice,
            &group,
            self.cycle_time,
            config.target_dc_tick as u32,
        );
        let group = get_async_runtime().block_on(group.configure_dc_sync(
            maindevice,
            ethercrab::subdevice_group::DcConfiguration {
                start_delay: config.start_delay,
                sync0_period: config.sync0_period,
                sync0_shift: config.sync0_shift,
            },
        ))?;
        self.group = Group::PreOpPdiDc(group);
        Ok(())
    }

    fn into_safe_op(&mut self) -> Result<(), EthercatErr> {
        let Some(maindevice) = &self.maindevice else {
            return Err(EthercatErr::WrongState("into_safe_op"));
        };
        let group = match std::mem::take(&mut self.group) {
            Group::PreOpPdiDc(group) => group,
            other => {
                self.group = other;
                return Err(EthercatErr::WrongState("into_safe_op"));
            }
        };
        let group = get_async_runtime().block_on(group.into_safe_op(maindevice))?;
        self.group = Group::SafeOp(group);
        Ok(())
    }

    fn request_into_op(&mut self) -> Result<(), EthercatErr> {
        let Some(maindevice) = &self.maindevice else {
            return Err(EthercatErr::WrongState("request_into_op"));
        };
        let group = match std::mem::take(&mut self.group) {
            Group::SafeOp(group) => group,
            other => {
                self.group = other;
                return Err(EthercatErr::WrongState("request_into_op"));
            }
        };
        let group = get_async_runtime().block_on(group.request_into_op(maindevice))?;
        self.group = Group::Op(group);
        self.integral = 0;
        Ok(())
    }

    fn tx_rx(&mut self) -> Result<TxRxResult, EthercatErr> {
        let Some(maindevice) = &self.maindevice else {
            return Err(EthercatErr::WrongState("tx_rx"));
        };
        let rt = get_async_runtime();
        let cycle_start = Instant::now();
        let res = match &self.group {
            Group::PreOpPdiDc(group) => rt.block_on(group.tx_rx_dc(maindevice)),
            Group::SafeOp(group) => rt.block_on(group.tx_rx_dc(maindevice)),
            Group::Op(group) => rt.block_on(group.tx_rx_dc(maindevice)),
            _ => return Err(EthercatErr::WrongState("tx_rx")),
        };
        let res = match res {
            Ok(res) => res,
            // A dead TX/RX thread only shows up as timeouts or a lack of frame slots
            Err(error) => {
                return Err(match self.take_tx_rx_thread_exit() {
                    Some(reason) => EthercatErr::TxRxThreadExited(reason),
                    None => error.into(),
                });
            }
        };
        let next_cycle_wait = match self.group {
            Group::Op(_) => self.op_cycle_wait(cycle_start, res.extra.dc_system_time),
            _ => res.extra.next_cycle_wait,
        };
        Ok(TxRxResult {
            dc_system_time: res.extra.dc_system_time,
            next_cycle_wait,
            all_op: res.all_op(),
        })
    }

    fn get_subdevices(&self) -> Vec<MetaSubdevice> {
        self.subdevices.clone()
    }

    fn read_inputs(&self, buffer: &mut [u8]) {
        let (Some(maindevice), Group::Op(group)) = (&self.maindevice, &self.group) else {
            return;
        };
        for (meta, subdevice) in self.subdevices.iter().zip(group.iter(maindevice)) {
            // ethercrab gives every subdevice whole bytes
            if let Some(inputs) = buffer.get_mut(meta.start_tx / 8..meta.end_tx / 8) {
                inputs.copy_from_slice(subdevice.io_raw().inputs());
            }
        }
    }

    fn write_outputs(&mut self, outputs: &[u8]) {
        let (Some(maindevice), Group::Op(group)) = (&self.maindevice, &self.group) else {
            return;
        };
        for (meta, subdevice) in self.subdevices.iter().zip(group.iter(maindevice)) {
            if let Some(outputs) = outputs.get(meta.start_rx / 8..meta.end_rx / 8) {
                subdevice.outputs_raw_mut().copy_from_slice(outputs);
            }
        }
    }

    fn sdo_write<T: EthercatSdoBytes>(
        &mut self,
        device_address: u16,
        index: u16,
        sub_index: u8,
        value: T,
    ) -> Result<(), ChannelError> {
        let subdevice = self.preop_subdevice("SDO write", device_address)?;
        let bytes = value.to_bytes();
        let write = async {
            match T::SDO_TYPE {
                SdoType::BOOL => subdevice.sdo_write(index, sub_index, bytes[0] != 0).await,
                SdoType::U8 => subdevice.sdo_write(index, sub_index, bytes[0]).await,
                SdoType::U16 => {
                    let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                    subdevice.sdo_write(index, sub_index, value).await
                }
                SdoType::U32 => {
                    let value = u32::from_le_bytes(bytes);
                    subdevice.sdo_write(index, sub_index, value).await
                }
                SdoType::I16 => {
                    let value = i16::from_le_bytes([bytes[0], bytes[1]]);
                    subdevice.sdo_write(index, sub_index, value).await
                }
                SdoType::I32 => {
                    let value = i32::from_le_bytes(bytes);
                    subdevice.sdo_write(index, sub_index, value).await
                }
            }
        };
        get_async_runtime()
            .block_on(write)
            .map_err(|source| ChannelError::Sdo {
                index,
                sub_index,
                source,
            })
    }

    fn sdo_read<T: EthercatSdoBytes>(
        &mut self,
        device_address: u16,
        index: u16,
        sub_index: u8,
    ) -> Result<T, ChannelError> {
        let subdevice = self.preop_subdevice("SDO read", device_address)?;
        let read = async {
            Ok(match T::SDO_TYPE {
                SdoType::BOOL => subdevice
                    .sdo_read::<bool>(index, sub_index)
                    .await?
                    .to_bytes(),
                SdoType::U8 => subdevice.sdo_read::<u8>(index, sub_index).await?.to_bytes(),
                SdoType::U16 => subdevice
                    .sdo_read::<u16>(index, sub_index)
                    .await?
                    .to_bytes(),
                SdoType::U32 => subdevice
                    .sdo_read::<u32>(index, sub_index)
                    .await?
                    .to_bytes(),
                SdoType::I16 => subdevice
                    .sdo_read::<i16>(index, sub_index)
                    .await?
                    .to_bytes(),
                SdoType::I32 => subdevice
                    .sdo_read::<i32>(index, sub_index)
                    .await?
                    .to_bytes(),
            })
        };
        let bytes = get_async_runtime()
            .block_on(read)
            .map_err(|source| ChannelError::Sdo {
                index,
                sub_index,
                source,
            })?;
        Ok(T::from_bytes(bytes))
    }

    fn eeprom_read_u16(
        &mut self,
        device_address: u16,
        word_address: u16,
    ) -> Result<u16, ChannelError> {
        let (maindevice, group) = self.preop("EEPROM read")?;
        let subdevice = group
            .iter(maindevice)
            .find(|subdevice| subdevice.configured_address() == device_address)
            .ok_or(ChannelError::UnknownSubdevice(device_address))?;
        Ok(get_async_runtime().block_on(subdevice.eeprom_read::<u16>(maindevice, word_address))?)
    }

    fn eeprom_write_u16(
        &mut self,
        device_address: u16,
        word_address: u16,
        word: u16,
    ) -> Result<(), ChannelError> {
        let (maindevice, group) = self.preop("EEPROM write")?;
        let subdevice = group
            .iter(maindevice)
            .find(|subdevice| subdevice.configured_address() == device_address)
            .ok_or(ChannelError::UnknownSubdevice(device_address))?;
        Ok(
            get_async_runtime().block_on(subdevice.eeprom_write_dangerously(
                maindevice,
                word_address,
                word,
            ))?,
        )
    }

    fn enable_dc_sync0(&mut self, device_address: u16) -> Result<(), ChannelError> {
        self.preop_subdevice_mut("enabling DC SYNC0", device_address)?
            .set_dc_sync(DcSync::Sync0);
        Ok(())
    }

    fn enable_dc_sync01(
        &mut self,
        device_address: u16,
        sync1_period: Duration,
    ) -> Result<(), ChannelError> {
        self.preop_subdevice_mut("enabling DC SYNC0/1", device_address)?
            .set_dc_sync(DcSync::Sync01 { sync1_period });
        Ok(())
    }

    fn configure_oversampling(
        &mut self,
        device_address: u16,
        oversampling_settings: &[(u16, u16)],
    ) -> Result<(), ChannelError> {
        self.preop_subdevice_mut("configuring oversampling", device_address)?
            .set_oversampling(oversampling_settings);
        Ok(())
    }

    fn register_read(&mut self, device_address: u16, register: u16) -> Result<u16, ChannelError> {
        let Some(maindevice) = &self.maindevice else {
            return Err(ChannelError::WrongState("register read"));
        };
        Ok(get_async_runtime()
            .block_on(Command::fprd(device_address, register).receive::<u16>(maindevice))?)
    }

    fn al_status_snapshot(&mut self) -> Vec<SubDeviceAlStatus> {
        let Some(maindevice) = &self.maindevice else {
            return Vec::new();
        };
        // Before `init` has found the subdevices, ask whoever is there
        let devices = if self.subdevices.is_empty() {
            fallback_addresses(maindevice)
        } else {
            self.subdevices
                .iter()
                .map(|meta| {
                    let name = meta
                        .get_name()
                        .unwrap_or_else(|_| format!("{:#06x}", meta.device_address));
                    (meta.device_address, name)
                })
                .collect()
        };
        get_async_runtime().block_on(read_al_statuses(maindevice, &devices))
    }
}
