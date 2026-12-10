use crate::ChannelRequest;
use crate::EtherCATThreadResponseChannel;
use crate::EthercatErr;
use crate::TripleBufProducer;
use crate::ethercrab_impl::ConfiguredWatchdog;
use crate::ethercrab_impl::apply_default_sync_manager_watchdogs;
use crate::ethercrab_impl::compute_effective_stale_threshold;
use crate::ethercrab_impl::configure_oversampling;
use crate::ethercrab_impl::eeprom_read;
use crate::ethercrab_impl::eeprom_write;
use crate::ethercrab_impl::enable_dc_sync;
use crate::ethercrab_impl::enable_dc_sync01;
use crate::ethercrab_impl::probe_safeop_with_watchdog_fallback;
use crate::ethercrab_impl::sdo_read;
use crate::ethercrab_impl::sdo_write;
use crate::ethercrab_impl::set_sync_manager_watchdog_tracked;
use crate::op_cycle::{
    OpFailureTracker, SubdeviceOpState, compute_rescued_retries, compute_subdevice_op_mask,
    drain_recovery_events, is_retryable, read_carrier_down, service_op_recovery,
};
use crate::op_recovery::{OpRecoveryConfig, OpRecoveryTracker};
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
    MainDevice, MainDeviceConfig, RegisterAddress, RetryBehaviour, SubDeviceGroup, Timeouts,
    subdevice_group::{DcConfiguration, HasDc, NoDc, Op, PreOpPdi},
};
use libc::{MCL_CURRENT, MCL_FUTURE, mlockall};
#[cfg(target_os = "linux")]
use qitech_lib_common::set_irq_affinity;
use spin_sleep::SpinSleeper;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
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
            // Allow 2 retries with pdu_timeout = 50 ms so single-frame drops or non-RT startup
            // jitter spikes during init_single_group / into_pre_op_pdi do not abort startup,
            // while keeping worst-case lost-frame latency at 150 ms (half of legacy 300 ms).
            retry_behaviour: RetryBehaviour::Count(2),
            dc_static_sync_iterations: 10_000,
        },
    ));
    return (maindevice, tx_rx_thread);
}

/// Handle a request in PreOp. Returns the response channel of an accepted request to go to OP,
/// which is answered once the transition has finished.
fn handle_channel_requests(
    msg: ChannelRequest,
    maindev: &MainDevice<'_>,
    mut preop_group: &mut SubDeviceGroup<MAX_SUBDEVICES, PDI_LEN, ethercrab::DefaultLock>,
    explicit_watchdog_addresses: &mut Vec<u16>,
    configured_watchdogs: &mut Vec<ConfiguredWatchdog>,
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
        ChannelRequests::SetSyncManagerWatchdog(device_address, duration) => {
            let res =
                set_sync_manager_watchdog_tracked(preop_group, maindev, device_address, duration)
                    .map(|tracked| {
                        if !explicit_watchdog_addresses.contains(&device_address) {
                            explicit_watchdog_addresses.push(device_address);
                        }
                        if let Some(existing) = configured_watchdogs
                            .iter_mut()
                            .find(|w| w.device_address == device_address)
                        {
                            existing.effective_duration = tracked.effective_duration;
                            existing.changed = tracked.changed;
                            existing.reverted = false;
                        } else {
                            configured_watchdogs.push(tracked);
                        }
                    });
            send_response(
                msg.response_channel,
                ChannelResponse::SetSyncManagerWatchdogResponse(res),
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

fn should_poll_dc_sync_diff(
    support: ethercrab::DcSupport,
    configured_address: u16,
    dc_ref_address: Option<u16>,
) -> bool {
    support.enhanced() && Some(configured_address) != dc_ref_address
}

enum DcDiffRead {
    Sample(i32),
    Unsupported,
    TransportError,
}

fn classify_dc_diff_read(result: &Result<u32, ethercrab::error::Error>) -> DcDiffRead {
    match *result {
        Ok(value) => {
            let flag = 0b1u32 << 31;
            let diff = if value >= flag {
                -((value & !flag) as i32)
            } else {
                value as i32
            };
            DcDiffRead::Sample(diff)
        }
        // ESCs without register 0x092C (DcSystemTimeDifference) answer with WorkingCounter=0.
        Err(ethercrab::error::Error::WorkingCounter { .. }) => DcDiffRead::Unsupported,
        Err(_) => DcDiffRead::TransportError,
    }
}

struct DcStaticSyncState {
    averages: Vec<ExponentialMovingAverage>,
    valid_samples: u32,
    last_max_deviation: u32,
    last_error: Option<String>,
}

impl DcStaticSyncState {
    fn new(subdevice_count: usize) -> Self {
        let mut averages = Vec::with_capacity(subdevice_count);
        for _ in 0..subdevice_count {
            averages.push(ExponentialMovingAverage::new(64).expect("Should never fail"));
        }
        Self {
            averages,
            valid_samples: 0,
            last_max_deviation: u32::MAX,
            last_error: None,
        }
    }

    fn record_transport_error(&mut self, msg: String) {
        self.last_error = Some(msg);
    }

    fn record_window(
        &mut self,
        samples: &[(usize, Result<u32, ethercrab::error::Error>)],
        err_context: impl Fn(usize, &ethercrab::error::Error) -> String,
    ) -> bool {
        let mut max_deviation: u32 = 0;
        let mut sampled_devices: usize = 0;
        let mut had_read_error = false;

        for (idx, res) in samples {
            match classify_dc_diff_read(res) {
                DcDiffRead::Sample(diff) => {
                    sampled_devices += 1;
                    let ema_next = self.averages[*idx].next(diff as f64);
                    max_deviation = max_deviation.max(ema_next.abs() as u32);
                }
                DcDiffRead::Unsupported => {}
                DcDiffRead::TransportError => {
                    had_read_error = true;
                    if let Err(err) = res {
                        self.last_error = Some(err_context(*idx, err));
                    }
                }
            }
        }

        if !had_read_error {
            self.valid_samples = self.valid_samples.saturating_add(1);
            self.last_max_deviation = max_deviation;
            self.last_error = None;
            return self.valid_samples >= DC_STATIC_SYNC_MIN_SAMPLES
                && (sampled_devices == 0 || max_deviation < 300);
        }

        false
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
        let mut cycle_had_error = false;
        // Mirrors ethercrab::dc::configure_dc: the first subdevice with dc_support().any()
        // is the DC reference clock (and has no DcSystemTimeDifference follower offset).
        let dc_ref_address = group_preop_pdi
            .iter(main_device)
            .find(|s| s.dc_support().any())
            .map(|s| s.configured_address());
        let subdevices_meta: Vec<(u16, String, bool)> = group_preop_pdi
            .iter(main_device)
            .map(|s| {
                let addr = s.configured_address();
                let poll = should_poll_dc_sync_diff(s.dc_support(), addr, dc_ref_address);
                (addr, s.name().to_string(), poll)
            })
            .collect();
        let mut sync_state = DcStaticSyncState::new(subdevices_meta.len());
        let mut readings = Vec::with_capacity(subdevices_meta.len());

        loop {
            if let Some(reason) = self.take_tx_rx_thread_exit() {
                return Err(EthercatErr::TxRxThreadExited(reason));
            }
            if started.elapsed() >= DC_STATIC_SYNC_TIMEOUT {
                let err_suffix = sync_state
                    .last_error
                    .as_deref()
                    .map(|e| format!(", last_error={e}"))
                    .unwrap_or_default();
                return rt.block_on(self.record(
                    EtherCATTransition::ConfigureDcSync,
                    main_device,
                    started,
                    Err::<PreopPdiNoDcGroup, _>(format!(
                        "dc_static_sync timed out after {}s (valid_samples={}, last_max_deviation={}{err_suffix})",
                        DC_STATIC_SYNC_TIMEOUT.as_secs(),
                        sync_state.valid_samples,
                        sync_state.last_max_deviation,
                    )),
                ));
            }

            let deadline = Instant::now() + Duration::from_micros(cycle_time);
            if let Err(err) = rt.block_on(group_preop_pdi.tx_rx_sync_system_time(main_device)) {
                cycle_had_error = true;
                sync_state.record_transport_error(format!("tx_rx_sync_system_time: {err}"));
            }
            if sample_window.elapsed() >= Duration::from_millis(25) {
                sample_window = Instant::now();
                if cycle_had_error {
                    cycle_had_error = false;
                    spinner.sleep_until(deadline);
                    continue;
                }

                readings.clear();
                for (idx, s1) in group_preop_pdi.iter(main_device).enumerate() {
                    if !subdevices_meta[idx].2 {
                        continue;
                    }
                    let res = rt
                        .block_on(s1.register_read::<u32>(RegisterAddress::DcSystemTimeDifference));
                    readings.push((idx, res));
                }

                if sync_state.record_window(&readings, |idx, err| {
                    let (addr, ref name, _) = subdevices_meta[idx];
                    format!("subdevice {addr:#06x} ({name}): {err}")
                }) {
                    break;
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

        let Some(op_request) = handle_channel_requests(
            msg,
            maindevice,
            &mut group,
            &mut self.explicit_watchdog_addresses,
            &mut self.configured_watchdogs,
        ) else {
            return Ok(PreopResult::Preop(group));
        };
        self.pending_state_change = Some(op_request);

        if let Some(default_watchdog) = self.current_config.default_sync_manager_watchdog {
            match apply_default_sync_manager_watchdogs(
                &group,
                maindevice,
                default_watchdog,
                &self.explicit_watchdog_addresses,
            ) {
                Ok(defaults) => self.configured_watchdogs.extend(defaults),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        duration_ms = default_watchdog.as_millis() as u64,
                        "failed to apply default SyncManager watchdogs in PreOp; continuing with existing terminal settings"
                    );
                }
            }
        }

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

        if !self.configured_watchdogs.is_empty() {
            rt.block_on(probe_safeop_with_watchdog_fallback(
                maindevice,
                &mut self.configured_watchdogs,
            ));
            self.op_mask_stale_threshold = compute_effective_stale_threshold(
                &self.configured_watchdogs,
                self.op_mask_stale_threshold,
            );
        }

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
        let mut failure_tracker = OpFailureTracker::new(
            self.current_config
                .op_recovery
                .stable_cycles_before_recovery,
            self.current_config.max_consecutive_tx_rx_failures,
            self.current_config.max_consecutive_failure_duration,
            self.op_mask_stale_threshold,
        );
        let pdu_timeout = self.current_config.pdu_timeout;
        let carrier_path = self
            .interface
            .as_deref()
            .map(|iface| PathBuf::from(format!("/sys/class/net/{iface}/carrier")));
        let mut op_state = SubdeviceOpState::default();
        let mut op_ramp_recovery = OpRecoveryTracker::new(OpRecoveryConfig {
            window: Duration::from_secs(30),
            ..self.current_config.op_recovery
        });
        let mut op_recovery = OpRecoveryTracker::new(self.current_config.op_recovery);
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
                    let rescued_retries =
                        compute_rescued_retries(cycle_start.elapsed(), pdu_timeout);
                    if rescued_retries > 0 {
                        let carrier_down = carrier_path.as_deref().is_some_and(read_carrier_down);
                        let _ = self.op_error_tx.send(OpCycleError {
                            cycle: self.cycle.load(Relaxed),
                            failure: OpCycleFailure::RescuedRetry,
                            consecutive_failures: 0,
                            failure_duration: Duration::ZERO,
                            fatal: false,
                            rescued_retries,
                            carrier_down,
                        });
                    }
                    if let Some((recovered_after_failures, outage_ms)) =
                        failure_tracker.record_success(cycle_start)
                    {
                        tracing::debug!(
                            recovered_after_failures,
                            outage_ms,
                            all_op = response.all_op(),
                            "cyclic EtherCAT exchange resumed after failure streak"
                        );
                        dc_frame_pi_state.integral = 0;
                    }
                    response
                }
                Err(error) => {
                    let outcome = failure_tracker.record_failure(Instant::now(), &error);
                    let carrier_down = carrier_path.as_deref().is_some_and(read_carrier_down);
                    if outcome.mark_op_mask_stale {
                        SubdeviceOpState::mark_stale(
                            &self.all_subdevices_operational,
                            &self.subdevice_op_mask,
                        );
                    }
                    // The client may have dropped its handle, which is no reason to stop,
                    // so send results are ignored below.

                    // A dead TX/RX thread only shows up here as timeouts or a lack of frame
                    // slots, and retrying can't bring it back.
                    if let Some(reason) = self.take_tx_rx_thread_exit() {
                        let _ = self.op_error_tx.send(OpCycleError {
                            cycle: self.cycle.load(Relaxed),
                            failure: OpCycleFailure::TxRxThreadExited(reason.clone()),
                            consecutive_failures: outcome.consecutive_failures,
                            failure_duration: outcome.failure_duration,
                            fatal: true,
                            rescued_retries: 0,
                            carrier_down,
                        });
                        tracing::error!("TX/RX thread stopped in OP: {reason}");
                        return Err(EthercatErr::TxRxThreadExited(reason));
                    }

                    let _ = self.op_error_tx.send(OpCycleError {
                        cycle: self.cycle.load(Relaxed),
                        failure: OpCycleFailure::TxRx(error.clone()),
                        consecutive_failures: outcome.consecutive_failures,
                        failure_duration: outcome.failure_duration,
                        fatal: outcome.fatal,
                        rescued_retries: 0,
                        carrier_down,
                    });
                    if outcome.fatal {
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
                            consecutive_failures: outcome.consecutive_failures,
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
                        drain_recovery_events(
                            &mut op_ramp_recovery,
                            &subdevice_addresses[..group_device_count],
                            true,
                        );
                        if op_ramp_recovery.has_active_work()
                            && failure_tracker.is_stable_for_recovery()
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

            let all_op = op_state.observe_and_publish(
                &response.subdevice_states,
                &subdevice_addresses[..group_device_count],
                response.all_op(),
                cycle_start,
                &self.all_subdevices_operational,
                &self.subdevice_op_mask,
            );
            if !all_op || op_recovery.has_non_idle_slots() {
                op_recovery.observe_states(
                    &response.subdevice_states,
                    &subdevice_identities[..group_device_count],
                    cycle_start,
                );
                drain_recovery_events(
                    &mut op_recovery,
                    &subdevice_addresses[..group_device_count],
                    false,
                );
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
                && failure_tracker.is_stable_for_recovery()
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
                        self.explicit_watchdog_addresses.clear();
                        self.configured_watchdogs.clear();
                        self.op_mask_stale_threshold = crate::op_cycle::OP_MASK_STALE_THRESHOLD;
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
    use super::{
        DC_STATIC_SYNC_MIN_SAMPLES, DcStaticSyncState, panic_message, should_poll_dc_sync_diff,
    };
    use ethercrab::DcSupport;
    use ethercrab::error::{Error, TimeoutError};
    use std::panic::catch_unwind;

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
    fn dc_static_sync_skips_ref_and_wkc_unsupported_and_converges_on_signed_diffs() {
        let dc_ref = Some(0x1000);
        // EK1100 (RefOnly / ref clock), another Bits64 acting as ref, and EL2002 (None) are skipped.
        assert!(!should_poll_dc_sync_diff(
            DcSupport::RefOnly,
            0x1000,
            dc_ref
        ));
        assert!(!should_poll_dc_sync_diff(DcSupport::Bits64, 0x1000, dc_ref));
        assert!(!should_poll_dc_sync_diff(DcSupport::None, 0x1001, dc_ref));
        // Downstream enhanced DC sync followers are polled.
        assert!(should_poll_dc_sync_diff(DcSupport::Bits64, 0x1002, dc_ref));
        assert!(should_poll_dc_sync_diff(DcSupport::Bits32, 0x1004, dc_ref));

        let mut state = DcStaticSyncState::new(5);
        for window in 1..=DC_STATIC_SYNC_MIN_SAMPLES {
            let samples = vec![
                (
                    2,
                    Err(Error::WorkingCounter {
                        expected: 1,
                        received: 0,
                    }),
                ),
                (3, Ok(40)),
                (4, Ok((1u32 << 31) | 50)),
            ];
            let converged = state.record_window(&samples, |idx, err| format!("{idx}: {err}"));
            assert_eq!(converged, window == DC_STATIC_SYNC_MIN_SAMPLES);
        }
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES);
        assert!(state.last_max_deviation < 300);
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn dc_static_sync_rejects_high_negative_deviation_and_transport_timeouts() {
        let mut state = DcStaticSyncState::new(2);
        // Sign-magnitude -500 ns exceeds <300 ns threshold across all 8 windows.
        for _ in 0..DC_STATIC_SYNC_MIN_SAMPLES {
            let samples = vec![(0, Ok((1u32 << 31) | 500))];
            assert!(!state.record_window(&samples, |idx, err| format!("{idx}: {err}")));
        }
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES);
        assert!(state.last_max_deviation >= 300);

        // Transport errors must stall sample count and record failing subdevice context.
        let timeout_samples = vec![(1, Err(Error::Timeout(TimeoutError::Pdu)))];
        assert!(!state.record_window(&timeout_samples, |idx, err| {
            format!("subdevice #{idx} (EL7031): {err}")
        }));
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES);
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("subdevice #1 (EL7031)"))
        );

        // A clean low-deviation window on subdevice #1 clears last_error and converges.
        let clean_samples = vec![(1, Ok(20))];
        assert!(state.record_window(&clean_samples, |idx, err| format!("{idx}: {err}")));
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES + 1);
        assert_eq!(state.last_error, None);
    }
}
