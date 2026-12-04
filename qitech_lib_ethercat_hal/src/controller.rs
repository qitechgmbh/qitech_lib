use crate::ChannelRequest;
use crate::EtherCATThreadResponseChannel;
use crate::EthercatErr;
use crate::TripleBufProducer;
use crate::ethercrab_impl::configure_oversampling;
use crate::ethercrab_impl::eeprom_read;
use crate::ethercrab_impl::eeprom_write;
use crate::ethercrab_impl::enable_dc_sync;
use crate::ethercrab_impl::enable_dc_sync01;
use crate::ethercrab_impl::sdo_read;
use crate::ethercrab_impl::sdo_write;
use crate::op_recovery::{
    AL_CONTROL_OP, AL_CONTROL_SAFEOP_ACK, InspectDecision, OpRecoveryConfig, OpRecoveryTracker,
    RecoveryAction, RecoveryEvent,
};
use crate::{
    ChannelRequests, ChannelResponse, Consumer, ETHERCAT_TX_RX_SIZE, EtherCATState, MAX_SUBDEVICES,
    PDI_LEN, PDU_STORAGE, Producer, al_diagnostics::EtherCATTransition, get_async_runtime,
    sdo::SdoType, send_response,
};
use crate::{EtherCATController, Mailbox, set_current_thread_rt_priority};
use crate::{MasterTxRxConfig, RtOptimizationConfig};
use crate::{OpCycleError, OpCycleFailure};
use ethercrab::std::ethercat_now;
use ethercrab::subdevice_group::CycleInfo;
use ethercrab::{
    AlStatusCode, Command, MainDevice, MainDeviceConfig, RegisterAddress, RetryBehaviour,
    SubDeviceGroup, Timeouts,
    subdevice_group::{DcConfiguration, HasDc, NoDc, Op, PreOpPdi},
};
use libc::{MCL_CURRENT, MCL_FUTURE, mlockall};
#[cfg(target_os = "linux")]
use qitech_lib_common::set_irq_affinity;
use spin_sleep::SpinSleeper;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};
use ta::{Next, indicators::ExponentialMovingAverage};

type PreopGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock>;
type PreopPdiNoDcGroup =
    SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock, PreOpPdi, NoDc>;
type PreopPdiDcGroup =
    SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock, PreOpPdi, HasDc>;
type OpGroup = SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock, Op, HasDc>;
enum PreopResult {
    Preop(PreopGroup),
    PreopPdiDc(PreopPdiDcGroup),
}

const DC_STATIC_SYNC_MIN_SAMPLES: u32 = 8;
const DC_STATIC_SYNC_TIMEOUT: Duration = Duration::from_secs(3);
const SAFEOP_DC_WARMUP_CYCLES: u32 = 100;
const OP_RAMP_RECOVERY_START_CYCLE: u32 = 500;
const OP_MASK_STALE_THRESHOLD: Duration = Duration::from_millis(100);

fn compute_subdevice_op_mask(states: &[ethercrab::SubDeviceState], addresses: &[u16]) -> u32 {
    let mut mask = 0u32;
    for (&state, &addr) in states.iter().zip(addresses.iter()) {
        if state == ethercrab::SubDeviceState::Op
            && let Some(bit) = crate::subdevice_op_bit(addr)
        {
            mask |= bit;
        }
    }
    mask
}

#[derive(Default)]
struct DcFramePiState {
    integral: i64,
    error: i64,
    delta: i64,
}

fn setup_tx_rx_thread(
    interface: String,
    opt: Option<RtOptimizationConfig>,
    tx_rx_config: MasterTxRxConfig,
    pdu_timeout: Duration,
) -> (Option<MainDevice<'static>>, JoinHandle<Result<(), String>>) {
    let (tx, rx, pdu) = PDU_STORAGE.try_split().expect("can only split once");
    let pdu_tx = tx;
    let pdu_rx = rx;

    let tx_rx_thread = std::thread::Builder::new()
        .name("EthercatTxRxThread".to_owned())
        .spawn(move || {
            match opt {
                Some(opt) => {
                    let id = core_affinity::CoreId {
                        id: opt.ethercat_io_thread_core,
                    };
                    set_current_thread_rt_priority(opt.ethercat_io_thread_priority as i32);
                    // Pin to the last core (e.g., Core 3 on a 4-core system)
                    core_affinity::set_for_current(id);
                    #[cfg(target_os = "linux")]
                    if let Some(irq_core) = opt.pin_irq_core {
                        if let Err(e) = set_irq_affinity(&interface, irq_core as u32) {
                            tracing::warn!(
                                "set_irq_affinity failed, performance may be degraded: {e}"
                            );
                        }
                    }
                }
                None => (),
            };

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
        .expect("Failed to spawn TX/RX thread");

    let maindevice = Some(MainDevice::new(
        pdu,
        Timeouts {
            state_transition: Duration::from_millis(20000),
            pdu: pdu_timeout,
            eeprom: Duration::from_millis(100),
            wait_loop_delay: Duration::from_millis(0),
            mailbox_echo: Duration::from_millis(100),
            mailbox_response: Duration::from_millis(1000),
        },
        MainDeviceConfig {
            retry_behaviour: RetryBehaviour::Count(0),
            dc_static_sync_iterations: 10_000,
        },
    ));
    return (maindevice, tx_rx_thread);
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

async fn service_op_recovery(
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

/// Whether a failed `tx_rx_dc` may succeed on the next cycle. Errors `tx_rx_dc` can't
/// transiently recover from (state transitions, SDO, EEPROM, socket death) remain fatal.
fn is_retryable(error: &ethercrab::error::Error) -> bool {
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

fn should_abort_op_cycle(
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

/// Handle a request in PreOp. Returns the response channel of an accepted request to go to OP,
/// which is answered once the transition has finished.
fn handle_channel_requests(
    msg: ChannelRequest,
    maindev: &MainDevice<'_>,
    mut preop_group: &mut SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock>,
) -> Option<EtherCATThreadResponseChannel> {
    match msg.channel_request {
        ChannelRequests::ChangeState(ether_catstate) => {
            let res = match ether_catstate {
                EtherCATState::Op => return Some(msg.response_channel),
                EtherCATState::NoInterface | EtherCATState::PreOp => Ok(()),
                to => Err(EthercatErr::InvalidStateChange {
                    from: EtherCATState::PreOp,
                    to,
                }),
            };
            send_response(msg.response_channel, ChannelResponse::ChangeState(res));
            None
        }
        // Not yet implemented
        ChannelRequests::Shutdown() => None,
        ChannelRequests::SdoWriteRequest(request) => {
            let res = sdo_write(maindev, preop_group, request);
            send_response(msg.response_channel, ChannelResponse::SdoWriteResponse(res));
            None
        }
        ChannelRequests::SdoReadRequest(request) => {
            match request.type_flag {
                SdoType::BOOL => {
                    let res = sdo_read::<bool>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseBool(res));
                }
                SdoType::U8 => {
                    let res = sdo_read::<u8>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseU8(res));
                }
                SdoType::U16 => {
                    let res = sdo_read::<u16>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseU16(res));
                }
                SdoType::U32 => {
                    let res = sdo_read::<u32>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseU32(res));
                }
                SdoType::I16 => {
                    let res = sdo_read::<i16>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseI16(res));
                }
                SdoType::I32 => {
                    let res = sdo_read::<i32>(maindev, preop_group, request);
                    send_response(msg.response_channel, ChannelResponse::SdoResponseI32(res));
                }
            }

            None
        }
        ChannelRequests::EepromRead {
            device_address,
            word_address,
        } => {
            let res = eeprom_read(maindev, preop_group, device_address, word_address);
            send_response(
                msg.response_channel,
                ChannelResponse::EepromReadResponse(res),
            );
            None
        }
        ChannelRequests::EepromWrite {
            device_address,
            word_address,
            value,
        } => {
            let res = eeprom_write(maindev, preop_group, device_address, word_address, value);
            send_response(
                msg.response_channel,
                ChannelResponse::EepromWriteResponse(res),
            );
            None
        }
        ChannelRequests::EnableDCSync0(device_address) => {
            let res = enable_dc_sync(&mut preop_group, maindev, device_address);
            send_response(
                msg.response_channel,
                ChannelResponse::EnableDCSync0Response(res),
            );
            None
        }
        ChannelRequests::EnableDCSync01(device_address, sync1_period) => {
            let res = enable_dc_sync01(&mut preop_group, maindev, device_address, sync1_period);
            send_response(
                msg.response_channel,
                ChannelResponse::EnableDCSync01Response(res),
            );
            None
        }
        ChannelRequests::ConfigureOversampling(device_address, oversampling_settings) => {
            let res = configure_oversampling(
                &mut preop_group,
                maindev,
                device_address,
                &oversampling_settings,
            );
            send_response(
                msg.response_channel,
                ChannelResponse::ConfigureOversamplingResponse(res),
            );
            None
        }
        ChannelRequests::BulkSdoWrite(sdo_requests) => {
            let mut failed_writes = vec![];
            for write in sdo_requests {
                let sdo_index = write.sdo_index;
                if let Err(e) = sdo_write(maindev, preop_group, write) {
                    failed_writes.push((sdo_index, e));
                }
            }
            send_response(
                msg.response_channel,
                ChannelResponse::BulkSdoWriteResponse(failed_writes),
            );
            None
        }
    }
}

/// The message passed to `panic!`, if it was a string.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        message.to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

impl EtherCATController<Arc<Mailbox>, TripleBufProducer> {
    fn dc_static_sync(
        &mut self,
        main_device: &MainDevice<'_>,
        group_preop_pdi: PreopPdiNoDcGroup,
        cycle_time: u64,
        spinner: SpinSleeper,
    ) -> Result<PreopPdiNoDcGroup, EthercatErr> {
        let rt = get_async_runtime();
        let started = Instant::now();
        let mut sample_window = Instant::now();
        let mut valid_samples: u32 = 0;
        let mut last_max_deviation: u32 = u32::MAX;
        let mut cycle_had_error = false;
        let dc_device_count = group_preop_pdi
            .iter(main_device)
            .filter(|s| s.dc_support() != ethercrab::DcSupport::None)
            .count();
        let mut averages = Vec::with_capacity(group_preop_pdi.len());
        for _ in 0..group_preop_pdi.len() {
            averages.push(ExponentialMovingAverage::new(64).expect("Should never fail"));
        }

        loop {
            if let Some(reason) = self.take_tx_rx_thread_exit() {
                return Err(EthercatErr::TxRxThreadExited(reason));
            }
            if started.elapsed() >= DC_STATIC_SYNC_TIMEOUT {
                return rt.block_on(self.record(
                    EtherCATTransition::ConfigureDcSync,
                    main_device,
                    started,
                    Err::<PreopPdiNoDcGroup, _>(format!(
                        "dc_static_sync timed out after {}s (valid_samples={valid_samples}, last_max_deviation={last_max_deviation})",
                        DC_STATIC_SYNC_TIMEOUT.as_secs()
                    )),
                ));
            }

            let deadline = Instant::now() + Duration::from_micros(cycle_time);
            if rt
                .block_on(group_preop_pdi.tx_rx_sync_system_time(main_device))
                .is_err()
            {
                cycle_had_error = true;
            }
            if sample_window.elapsed() >= Duration::from_millis(25) {
                sample_window = Instant::now();
                if cycle_had_error {
                    cycle_had_error = false;
                    spinner.sleep_until(deadline);
                    continue;
                }

                let mut max_deviation: u32 = 0;
                let mut valid_dc_devices: usize = 0;
                let mut had_read_error = false;
                for (s1, ema) in group_preop_pdi.iter(main_device).zip(averages.iter_mut()) {
                    if s1.dc_support() == ethercrab::DcSupport::None {
                        continue;
                    }
                    match rt
                        .block_on(s1.register_read::<u32>(RegisterAddress::DcSystemTimeDifference))
                    {
                        Ok(value) => {
                            let flag = 0b1u32 << 31;
                            let diff = if value >= flag {
                                -((value & !flag) as i32)
                            } else {
                                value as i32
                            };
                            valid_dc_devices += 1;
                            let ema_next = ema.next(diff as f64);
                            max_deviation = max_deviation.max(ema_next.abs() as u32);
                        }
                        Err(_) => {
                            had_read_error = true;
                        }
                    }
                }

                if !had_read_error && valid_dc_devices == dc_device_count {
                    valid_samples = valid_samples.saturating_add(1);
                    last_max_deviation = max_deviation;
                    if valid_samples >= DC_STATIC_SYNC_MIN_SAMPLES
                        && (dc_device_count == 0 || max_deviation < 300)
                    {
                        break;
                    }
                }
            }
            spinner.sleep_until(deadline);
        }
        Ok(group_preop_pdi)
    }

    // Why the TX/RX thread stopped, if it has. Joins it, so this returns the reason once.
    fn take_tx_rx_thread_exit(&mut self) -> Option<String> {
        if !self.tx_rx_thread.as_ref()?.is_finished() {
            return None;
        }
        let reason = match self.tx_rx_thread.take()?.join() {
            Ok(Ok(())) => "TX/RX task exited".to_string(),
            Ok(Err(reason)) => reason,
            Err(payload) => format!("TX/RX thread panicked: {}", panic_message(payload.as_ref())),
        };
        Some(reason)
    }

    fn apply_op_optimizations(&self) -> Result<(), EthercatErr> {
        match &self.current_config.realtime_optimizations {
            Some(opt) => {
                let id = core_affinity::CoreId {
                    id: opt.ethercat_loop_thread_core,
                };
                set_current_thread_rt_priority(opt.ethercat_loop_thread_priority as i32);
                core_affinity::set_for_current(id);
                if opt.lock_memory {
                    let flags = MCL_CURRENT | MCL_FUTURE;
                    let result = unsafe { mlockall(flags) };
                    if result != 0 {
                        return Err(EthercatErr::MemoryLock(result));
                    }
                }
            }
            None => (),
        };
        Ok(())
    }

    fn handle_preop(
        &mut self,
        group_opt: Option<PreopGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<PreopResult, EthercatErr> {
        let mut group = group_opt.unwrap();
        let rt = get_async_runtime();
        rt.block_on(self.service_diagnostic_request(maindevice));
        let msg = match self.rx_channel.try_recv() {
            Ok(value) => value,
            Err(_e) => return Ok(PreopResult::Preop(group)),
        };

        let Some(op_request) = handle_channel_requests(msg, maindevice, &mut group) else {
            return Ok(PreopResult::Preop(group));
        };
        self.pending_state_change = Some(op_request);

        let mut group_preop_pdi: PreopPdiNoDcGroup = rt.block_on(self.transition(
            EtherCATTransition::PreOpToPreOpPdi,
            maindevice,
            group.into_pre_op_pdi(maindevice),
        ))?;

        group_preop_pdi = self.dc_static_sync(
            maindevice,
            group_preop_pdi,
            self.current_config.target_cycle_time_us as u64,
            spinner,
        )?;

        // A bad DC config shows up as InvalidDcSyncConfiguration (0x0030).
        let group_preop_pdi_dc = rt.block_on(self.transition(
            EtherCATTransition::ConfigureDcSync,
            maindevice,
            group_preop_pdi.configure_dc_sync(
                maindevice,
                DcConfiguration {
                    start_delay: self.current_config.dc_config.start_delay,
                    sync0_period: self.current_config.dc_config.sync0_period,
                    sync0_shift: self.current_config.dc_config.sync0_shift,
                },
            ),
        ))?;
        self.state.store(EtherCATState::PreopPdi.into(), Relaxed);
        return Ok(PreopResult::PreopPdiDc(group_preop_pdi_dc));
    }

    fn handle_preop_pdi(
        &mut self,
        group_opt: Option<PreopPdiDcGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<(OpGroup, DcFramePiState), EthercatErr> {
        let rt = get_async_runtime();
        let group = group_opt.unwrap();
        // Needs to run atleast once
        let res = rt.block_on(self.guard(
            EtherCATTransition::TxRx(EtherCATState::PreopPdi),
            maindevice,
            group.tx_rx_dc(maindevice),
        ))?;
        spinner.sleep_until(Instant::now() + res.extra.next_cycle_wait);
        let group = rt.block_on(self.transition(
            EtherCATTransition::PreOpPdiToSafeOp,
            maindevice,
            group.into_safe_op(maindevice),
        ))?;

        // Apply RT scheduling and memory locking before SafeOp DC warmup and request_into_op
        // so mlockall does not stall the loop during the OP ramp.
        self.apply_op_optimizations()?;

        let mut dc_pi_state = DcFramePiState::default();
        let cycle_time_ns = self.current_config.target_cycle_time_us as i64 * 1000;
        let warmup_started = Instant::now();
        let mut warmup_failures: u32 = 0;
        let mut is_all_safe = false;

        for _ in 0..SAFEOP_DC_WARMUP_CYCLES {
            let cycle_start = Instant::now();
            match rt.block_on(group.tx_rx_dc(maindevice)) {
                Ok(res) => {
                    warmup_failures = 0;
                    is_all_safe = res.is_in_state(ethercrab::SubDeviceState::SafeOp);
                    self.calc_frame_timing(
                        cycle_start,
                        &res.extra,
                        &mut dc_pi_state,
                        cycle_time_ns,
                    );
                    spinner.sleep_until(self.next_cycle);
                }
                Err(err) => {
                    if let Some(reason) = self.take_tx_rx_thread_exit() {
                        return Err(EthercatErr::TxRxThreadExited(reason));
                    }
                    warmup_failures = warmup_failures.saturating_add(1);
                    if is_retryable(&err) && warmup_failures <= 10 {
                        self.next_cycle = cycle_start + Duration::from_nanos(cycle_time_ns as u64);
                        spinner.sleep_until(self.next_cycle);
                        continue;
                    }
                    rt.block_on(self.record(
                        EtherCATTransition::TxRx(EtherCATState::PreopPdi),
                        maindevice,
                        cycle_start,
                        Err::<(), _>(err),
                    ))?;
                }
            }
        }

        if !is_all_safe {
            return rt.block_on(self.record(
                EtherCATTransition::PreOpPdiToSafeOp,
                maindevice,
                warmup_started,
                Err::<(OpGroup, DcFramePiState), _>(
                    "not all subdevices remained in SafeOp after DC warmup",
                ),
            ));
        }

        let mut rx_offset = 0;
        let mut tx_offset = 0;
        let mut subdevice_guard = rt.block_on(self.subdevices.lock());
        for (i, subdevice) in group.iter(maindevice).enumerate() {
            let length_tx = subdevice.io_raw().inputs().len() * 8;
            let length_rx = subdevice.io_raw().outputs().len() * 8;

            subdevice_guard[i].start_tx = tx_offset;
            subdevice_guard[i].end_tx = tx_offset + length_tx;

            subdevice_guard[i].start_rx = rx_offset;
            subdevice_guard[i].end_rx = rx_offset + length_rx;

            rx_offset += length_rx;
            tx_offset += length_tx;
        }
        drop(subdevice_guard);

        let group_op = rt.block_on(self.guard(
            EtherCATTransition::SafeOpToOpRequest,
            maindevice,
            group.request_into_op(maindevice),
        ))?;
        self.state.store(EtherCATState::Op.into(), Relaxed);
        Ok((group_op, dc_pi_state))
    }

    fn calc_frame_timing(
        &mut self,
        cycle_start: Instant,
        cycle_info: &CycleInfo,
        state: &mut DcFramePiState,
        cycle_time_ns: i64,
    ) {
        // TODO Make these configurable?
        const PGAIN: f64 = 0.01 as f64;
        const IGAIN: f64 = 0.00002 as f64;
        // sync_offset_ns is 50% of macro cycle time(Sync1 FULL period)
        // This essentially means we send the frame 50% into the sync1 period
        let sync_offset_ns: i64 = cycle_time_ns / 2;
        state.delta = (cycle_info.dc_system_time - sync_offset_ns as u64) as i64 % cycle_time_ns;
        if state.delta > sync_offset_ns {
            state.delta = state.delta - cycle_time_ns
        }
        state.error = -state.delta;
        // Not sure what to clamp to, if at all Clamping seemed to have a negative effect? so just keep it as is
        state.integral = state.integral + state.error;
        // Maybe instead it makes sense to clamp offsettime?
        let offsettime = ((state.error as f64 * PGAIN) + (state.integral as f64 * IGAIN)) as i64;
        self.dc_system_time_ns
            .store(cycle_info.dc_system_time, Relaxed);
        self.next_cycle = cycle_start
            + Duration::from_nanos(
                (cycle_time_ns + offsettime.clamp(cycle_time_ns * -1, cycle_time_ns)) as u64,
            );
    }

    fn increment_cycle(&self) {
        if self.cycle.load(Relaxed) == u64::MAX {
            self.cycle.store(0, Relaxed);
        } else {
            self.cycle.fetch_add(1, Relaxed);
        }
    }

    async fn handle_op(
        &mut self,
        group_opt: Option<OpGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
        mut dc_frame_pi_state: DcFramePiState,
    ) -> Result<(), EthercatErr> {
        let mut is_all_op = false;
        let mut not_all_op_cycles: u32 = 0;
        let mut consecutive_failures: u32 = 0;
        let mut first_failure_at: Option<Instant> = None;
        let mut op_drop_logged = false;
        let mut op_lost_since: Option<Instant> = None;
        let mut op_ramp_recovery = OpRecoveryTracker::new(OpRecoveryConfig {
            window: Duration::from_secs(30),
            ..self.current_config.op_recovery
        });
        let mut op_recovery = OpRecoveryTracker::new(self.current_config.op_recovery);
        let required_stable_cycles = self
            .current_config
            .op_recovery
            .stable_cycles_before_recovery;
        let mut stable_tx_rx_cycles = required_stable_cycles;
        let ramp_started = Instant::now();
        let cycle_time_ns = self.current_config.target_cycle_time_us as i64 * 1000;
        let group = group_opt.unwrap();

        let mut subdevice_identities = [(0u32, 0u32); MAX_SUBDEVICES];
        let mut subdevice_addresses = [0u16; MAX_SUBDEVICES];
        let mut group_device_count = 0usize;
        for (i, subdevice) in group.iter(maindevice).enumerate() {
            if i >= MAX_SUBDEVICES {
                break;
            }
            let ident = subdevice.identity();
            subdevice_identities[i] = (ident.vendor_id, ident.product_id);
            subdevice_addresses[i] = subdevice.configured_address();
            group_device_count = i + 1;
        }

        loop {
            let cycle_start = Instant::now();
            let response = match group.tx_rx_dc(maindevice).await {
                Ok(response) => {
                    if consecutive_failures > 0 {
                        let outage_ms = first_failure_at
                            .map(|t| cycle_start.saturating_duration_since(t).as_millis() as u64)
                            .unwrap_or(0);
                        tracing::debug!(
                            recovered_after_failures = consecutive_failures,
                            outage_ms,
                            all_op = response.all_op(),
                            "cyclic EtherCAT exchange resumed after failure streak"
                        );
                        dc_frame_pi_state.integral = 0;
                        consecutive_failures = 0;
                        first_failure_at = None;
                    }
                    stable_tx_rx_cycles = stable_tx_rx_cycles.saturating_add(1);
                    response
                }
                Err(error) => {
                    if consecutive_failures == 0 {
                        first_failure_at = Some(cycle_start);
                    }
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    let failure_duration = first_failure_at.map_or(Duration::ZERO, |t| t.elapsed());
                    stable_tx_rx_cycles = 0;
                    if failure_duration >= OP_MASK_STALE_THRESHOLD {
                        self.subdevice_op_mask.store(0, Relaxed);
                        self.all_subdevices_operational.store(false, Relaxed);
                    }
                    // The client may have dropped its handle, which is no reason to stop,
                    // so send results are ignored below.

                    // A dead TX/RX thread only shows up here as timeouts or a lack of frame
                    // slots, and retrying can't bring it back.
                    if let Some(reason) = self.take_tx_rx_thread_exit() {
                        let _ = self.op_error_tx.send(OpCycleError {
                            cycle: self.cycle.load(Relaxed),
                            failure: OpCycleFailure::TxRxThreadExited(reason.clone()),
                            consecutive_failures,
                            failure_duration,
                            fatal: true,
                        });
                        tracing::error!("TX/RX thread stopped in OP: {reason}");
                        return Err(EthercatErr::TxRxThreadExited(reason));
                    }

                    let fatal = should_abort_op_cycle(
                        &error,
                        consecutive_failures,
                        self.current_config.max_consecutive_tx_rx_failures,
                        failure_duration,
                        self.current_config.max_consecutive_failure_duration,
                    );
                    let _ = self.op_error_tx.send(OpCycleError {
                        cycle: self.cycle.load(Relaxed),
                        failure: OpCycleFailure::TxRx(error.clone()),
                        consecutive_failures,
                        failure_duration,
                        fatal,
                    });
                    if fatal {
                        // Keep the failure in the transition log, like every other one
                        let _ = self
                            .record(
                                EtherCATTransition::TxRx(EtherCATState::Op),
                                maindevice,
                                cycle_start,
                                Err::<(), _>(error.clone()),
                            )
                            .await;
                        return Err(EthercatErr::TxRxFailed {
                            error,
                            consecutive_failures,
                        });
                    }

                    // No fresh inputs and no DC time this cycle, so skip the exchange
                    // and keep the previous cycle period.
                    self.next_cycle = cycle_start + Duration::from_nanos(cycle_time_ns as u64);
                    spinner.sleep_until(self.next_cycle);
                    let elapsed_us = cycle_start.elapsed().as_micros() as u64;
                    self.cycle_time_us.store(elapsed_us, Relaxed);
                    self.increment_cycle();
                    continue;
                }
            };

            self.calc_frame_timing(
                cycle_start,
                &response.extra,
                &mut dc_frame_pi_state,
                cycle_time_ns,
            );

            if !is_all_op {
                if response.all_op() {
                    let op_mask = compute_subdevice_op_mask(
                        &response.subdevice_states,
                        &subdevice_addresses[..group_device_count],
                    );
                    let mut subdevice_guard = self.subdevices.lock().await;
                    for i in 0..self.subdevice_count.load(Relaxed) {
                        subdevice_guard[i as usize].initialized = true;
                    }
                    self.subdevice_op_mask.store(op_mask, Relaxed);
                    self.all_subdevices_operational.store(true, Relaxed);
                    drop(subdevice_guard);
                    not_all_op_cycles = 0;
                    is_all_op = true;
                    if let Some(response_channel) = self.pending_state_change.take() {
                        send_response(response_channel, ChannelResponse::ChangeState(Ok(())));
                    }
                } else {
                    if not_all_op_cycles >= OP_RAMP_RECOVERY_START_CYCLE {
                        op_ramp_recovery.observe_states(
                            &response.subdevice_states,
                            &subdevice_identities[..group_device_count],
                            cycle_start,
                        );
                        while let Some(event) = op_ramp_recovery.take_event() {
                            if let RecoveryEvent::Recovered {
                                index,
                                attempts_in_window,
                                downtime,
                                last_status_code,
                            } = event
                            {
                                let addr = subdevice_addresses[index];
                                tracing::debug!(
                                    device_address = format_args!("{addr:#06x}"),
                                    attempts_in_window,
                                    downtime_ms = downtime.as_millis() as u64,
                                    ?last_status_code,
                                    "subdevice recovered to OP during startup ramp"
                                );
                            }
                        }
                        if op_ramp_recovery.has_active_work()
                            && stable_tx_rx_cycles >= required_stable_cycles
                        {
                            service_op_recovery(
                                &mut op_ramp_recovery,
                                maindevice,
                                &subdevice_addresses[..group_device_count],
                                cycle_start,
                            )
                            .await;
                        }
                    }
                    spinner.sleep_until(self.next_cycle);
                    self.cycle_time_us
                        .store(cycle_start.elapsed().as_micros() as u64, Relaxed);
                    not_all_op_cycles += 1;

                    if not_all_op_cycles >= self.current_config.op_ramp_grace_cycles {
                        self.record(
                            EtherCATTransition::OpRamp,
                            maindevice,
                            ramp_started,
                            Err::<(), _>(format!(
                                "not all subdevices reached OP within \
                                                 {not_all_op_cycles} cycles"
                            )),
                        )
                        .await?;
                    }
                    continue;
                }
            }

            let all_op = response.all_op();
            let op_mask = compute_subdevice_op_mask(
                &response.subdevice_states,
                &subdevice_addresses[..group_device_count],
            );
            self.all_subdevices_operational.store(all_op, Relaxed);
            self.subdevice_op_mask.store(op_mask, Relaxed);

            if !all_op && !op_drop_logged {
                op_drop_logged = true;
                op_lost_since = Some(cycle_start);
                tracing::error!(
                    states = ?response.subdevice_states,
                    "one or more EtherCAT subdevices left OP during cyclic exchange"
                );
            } else if all_op {
                op_drop_logged = false;
                if let Some(since) = op_lost_since.take() {
                    tracing::debug!(
                        not_all_op_ms =
                            cycle_start.saturating_duration_since(since).as_millis() as u64,
                        "all EtherCAT subdevices back in OP"
                    );
                }
            }
            if !all_op || op_recovery.has_non_idle_slots() {
                op_recovery.observe_states(
                    &response.subdevice_states,
                    &subdevice_identities[..group_device_count],
                    cycle_start,
                );
                while let Some(event) = op_recovery.take_event() {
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
                                "subdevice recovered to OP"
                            );
                        }
                        RecoveryEvent::NonTargetLockedOut {
                            index,
                            state,
                            vendor_id,
                            product_id,
                        } => {
                            let addr = subdevice_addresses[index];
                            tracing::warn!(
                                device_address = format_args!("{addr:#06x}"),
                                %state,
                                vendor_id = format_args!("{vendor_id:#06x}"),
                                product_id = format_args!("{product_id:#010x}"),
                                "subdevice left OP and is outside op_recovery identity allowlist"
                            );
                        }
                    }
                }
            }

            match self.input_producer.input_buffer_mut() {
                Some(buffer) => {
                    // We get a mutable slice to the whole buffer to make sub-slicing easier
                    let mut current_offset = 0;
                    for subdevice in group.iter(&maindevice) {
                        let len = subdevice.io_raw().inputs().len();
                        if current_offset + len <= ETHERCAT_TX_RX_SIZE {
                            buffer[current_offset..current_offset + len]
                                .copy_from_slice(subdevice.io_raw().inputs());
                            current_offset += len;
                        } else {
                            break;
                        }
                    }
                    self.input_producer.publish();
                }
                None => {}
            }
            self.inputs_ready.store(true, Relaxed);

            // Inside the window already reserved for the client side, so a
            // register read costs the cycle nothing it was going to use.
            let did_diag_io = self.service_diagnostic_request(maindevice).await;
            if !did_diag_io
                && op_recovery.has_active_work()
                && stable_tx_rx_cycles >= required_stable_cycles
            {
                service_op_recovery(
                    &mut op_recovery,
                    maindevice,
                    &subdevice_addresses[..group_device_count],
                    cycle_start,
                )
                .await;
            }

            // This gives the client side time to look at the inputs and write outputs
            // Might be a bit too tight if running < 125us but at that point it isnt really stable anyways
            spinner.sleep_until(self.next_cycle - Duration::from_nanos(10000));
            match self.output_consumer.read() {
                Some(full_buffer) => {
                    let mut current_offset = 0;
                    for subdevice in group.iter(&maindevice) {
                        let mut output = subdevice.outputs_raw_mut();
                        let len = output.len();
                        output.copy_from_slice(&full_buffer[current_offset..current_offset + len]);
                        current_offset += len;
                    }
                    self.output_consumer.finish_read();
                }
                None => {}
            };
            spinner.sleep_until(self.next_cycle);
            let elapsed_us = cycle_start.elapsed().as_micros() as u64;
            self.cycle_time_us.store(elapsed_us, Relaxed);
            self.increment_cycle();
            self.inputs_ready.store(false, Relaxed);
        }
    }

    pub fn ethercat_state_machine(&mut self) -> Result<(), EthercatErr> {
        // Catch panics here instead of installing a global panic hook, which would replace the
        // application's own. The controller is not touched again after a panic, so it is fine
        // that its state may be inconsistent.
        let result = match catch_unwind(AssertUnwindSafe(|| self.run_state_machine())) {
            Ok(result) => result,
            Err(payload) => {
                let message = panic_message(payload.as_ref());
                tracing::error!("EtherCAT state machine panicked: {message}");
                self.all_subdevices_operational.store(false, Relaxed);
                self.subdevice_op_mask.store(0, Relaxed);
                self.inputs_ready.store(false, Relaxed);
                self.state.store(EtherCATState::NoInterface.into(), Relaxed);
                Err(EthercatErr::Panicked(message))
            }
        };
        if result.is_err() {
            self.all_subdevices_operational.store(false, Relaxed);
            self.subdevice_op_mask.store(0, Relaxed);
            self.inputs_ready.store(false, Relaxed);
        }
        // The state machine only returns on failure, so tell a waiting state change why.
        if let (Err(err), Some(response_channel)) = (&result, self.pending_state_change.take()) {
            send_response(
                response_channel,
                ChannelResponse::ChangeState(Err(err.clone())),
            );
        }
        result
    }

    fn run_state_machine(&mut self) -> Result<(), EthercatErr> {
        let mut _ethercat_tx_rx_handle: Result<JoinHandle<()>, std::io::Error>;
        let mut group: Option<SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock>> =
            None;
        let mut group_preop_pdi_dc: Option<
            SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock, PreOpPdi, HasDc>,
        > = None;
        let mut group_op: Option<
            SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock, Op, HasDc>,
        > = None;
        let mut maindevice: Option<MainDevice> = None;
        let mut dc_frame_pi_state = DcFramePiState::default();
        let spinner = SpinSleeper::new(200_000);

        loop {
            let state: EtherCATState = self.state.load(Relaxed).into();

            match state {
                EtherCATState::NoInterface => {
                    if self.interface.is_some() {
                        self.state.store(EtherCATState::Init.into(), Relaxed);
                    }
                }
                EtherCATState::Boot => {
                    // Do Nothing
                }
                EtherCATState::Init => {
                    let msg = match self.rx_channel.try_recv() {
                        Ok(value) => value,
                        Err(_) => continue,
                    };

                    match msg.channel_request {
                        ChannelRequests::ChangeState(ether_catstate) => match ether_catstate {
                            EtherCATState::PreOp => (),
                            to => {
                                let err = EthercatErr::InvalidStateChange {
                                    from: EtherCATState::Init,
                                    to,
                                };
                                send_response(
                                    msg.response_channel,
                                    ChannelResponse::ChangeState(Err(err)),
                                );
                                continue;
                            }
                        },
                        // Not implemented yet
                        ChannelRequests::Shutdown() => continue,
                        _ => continue,
                    }

                    if self.interface.is_some() {
                        if let Some(reason) = self.take_tx_rx_thread_exit() {
                            return Err(EthercatErr::TxRxThreadExited(reason));
                        }
                        if maindevice.is_none() {
                            let tx_rx_thread;
                            (maindevice, tx_rx_thread) = setup_tx_rx_thread(
                                self.interface.clone().expect("Should be some"),
                                self.current_config.realtime_optimizations.clone(),
                                self.current_config.tx_rx_config.clone(),
                                self.current_config.pdu_timeout,
                            );
                            self.tx_rx_thread = Some(tx_rx_thread);
                        }
                        let rt = get_async_runtime();
                        let maindev = maindevice.as_ref().unwrap();

                        let res = rt.block_on(self.transition(
                            EtherCATTransition::InitGroup,
                            maindev,
                            maindev.init_single_group::<MAX_SUBDEVICES, PDI_LEN>(ethercat_now),
                        ));

                        group = Some(match res {
                            Ok(group) => group,
                            Err(err) => {
                                self.state.store(EtherCATState::Init.into(), Relaxed);
                                send_response(
                                    msg.response_channel,
                                    ChannelResponse::ChangeState(Err(err.into())),
                                );
                                continue;
                            }
                        });

                        let mut i = 0;
                        let mut subdevice_guard = rt.block_on(self.subdevices.lock());
                        for subdevice in group.as_ref().unwrap().iter(maindev) {
                            let bytes = subdevice.name().as_bytes();
                            let len = std::cmp::min(bytes.len(), 127);
                            // Copy the slice into the array
                            subdevice_guard[i].name[..len].copy_from_slice(&bytes[..len]);
                            subdevice_guard[i].product_id = subdevice.identity().product_id;
                            subdevice_guard[i].revision = subdevice.identity().revision;
                            subdevice_guard[i].vendor = subdevice.identity().vendor_id;
                            subdevice_guard[i].device_address = subdevice.configured_address();
                            i += 1;
                        }
                        self.subdevice_count.store(i as u64, Relaxed);
                        drop(subdevice_guard);
                        self.state.store(EtherCATState::PreOp.into(), Relaxed);
                        send_response(msg.response_channel, ChannelResponse::ChangeState(Ok(())));
                    }
                }
                EtherCATState::PreOp => {
                    let res = self.handle_preop(group, maindevice.as_ref().unwrap(), spinner)?;
                    match res {
                        PreopResult::Preop(preop_group) => group = Some(preop_group),
                        PreopResult::PreopPdiDc(preop_pdi_dc) => {
                            group = None;
                            group_preop_pdi_dc = Some(preop_pdi_dc);
                        }
                    }
                }
                EtherCATState::PreopPdi => {
                    let (op_group, pi_state) = self.handle_preop_pdi(
                        group_preop_pdi_dc,
                        maindevice.as_ref().unwrap(),
                        spinner,
                    )?;
                    group_op = Some(op_group);
                    dc_frame_pi_state = pi_state;
                    group_preop_pdi_dc = None;
                    continue;
                }

                EtherCATState::Op => {
                    let maindevice = maindevice.as_ref().unwrap();
                    return futures::executor::block_on(self.handle_op(
                        group_op,
                        maindevice,
                        spinner,
                        dc_frame_pi_state,
                    ));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_subdevice_op_mask, is_retryable, panic_message, should_abort_op_cycle};
    use std::panic::catch_unwind;
    use std::time::Duration;

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let payload = catch_unwind(|| panic!("static message")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "static message");

        let payload = catch_unwind(|| panic!("formatted {}", 42)).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "formatted 42");

        let payload = catch_unwind(|| std::panic::panic_any(7u32)).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "non-string panic payload");
    }

    #[test]
    fn retryable_error_classification() {
        use ethercrab::error::{Error, PduError, TimeoutError};
        assert!(is_retryable(&Error::Timeout(TimeoutError::Pdu)));
        assert!(is_retryable(&Error::WorkingCounter {
            expected: 3,
            received: 1,
        }));
        assert!(is_retryable(&Error::Pdu(PduError::Decode)));
        assert!(is_retryable(&Error::Pdu(PduError::InvalidIndex(0))));
        assert!(is_retryable(&Error::Pdu(PduError::InvalidFrameState)));
        assert!(is_retryable(&Error::Pdu(PduError::SwapState)));

        assert!(!is_retryable(&Error::Internal));
        assert!(!is_retryable(&Error::Pdu(PduError::TooLong)));
        assert!(!is_retryable(&Error::Pdu(PduError::CreateFrame)));
        assert!(!is_retryable(&Error::Pdu(PduError::Ethernet)));
        assert!(!is_retryable(&Error::StateTransition));
        assert!(!is_retryable(&Error::SendFrame));
        assert!(!is_retryable(&Error::ReceiveFrame));
        assert!(!is_retryable(&Error::PartialSend { len: 64, sent: 32 }));
    }

    #[test]
    fn should_abort_op_cycle_respects_retryability_count_and_wall_clock_duration() {
        use ethercrab::error::{Error, TimeoutError};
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
        assert!(!should_abort_op_cycle(
            &timeout_err,
            5,
            5,
            Duration::from_secs(10),
            None
        ));
    }

    #[test]
    fn compute_subdevice_op_mask_tracks_station_addresses_and_ignores_out_of_range() {
        use ethercrab::SubDeviceState;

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
        assert_eq!(mask & crate::subdevice_op_bit(0x1003).unwrap(), 0);
        assert_ne!(mask & crate::subdevice_op_bit(0x1002).unwrap(), 0);
        assert_ne!(mask & crate::subdevice_op_bit(0x1004).unwrap(), 0);
    }
}
