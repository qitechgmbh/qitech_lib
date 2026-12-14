use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::atomic::Ordering::Relaxed;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use ethercrab::MainDevice;
use ethercrab::MainDeviceConfig;
use ethercrab::RegisterAddress;
use ethercrab::RetryBehaviour;
use ethercrab::SubDeviceGroup;
use ethercrab::SubDeviceState;
use ethercrab::Timeouts;
use ethercrab::TxRxResponse;
use ethercrab::std::ethercat_now;
use ethercrab::subdevice_group::CycleInfo;
use ethercrab::subdevice_group::DcConfiguration;
use ethercrab::subdevice_group::HasDc;
use ethercrab::subdevice_group::NoDc;
use ethercrab::subdevice_group::Op;
use ethercrab::subdevice_group::PreOpPdi;
use libc::MCL_CURRENT;
use libc::MCL_FUTURE;
use libc::mlockall;
#[cfg(target_os = "linux")]
use qitech_lib_common::set_irq_affinity;
use spin_sleep::SpinSleeper;
use ta::Next;
use ta::indicators::ExponentialMovingAverage;

use crate::ChannelRequest;
use crate::ChannelRequests;
use crate::ChannelResponse;
use crate::Consumer;
use crate::ETHERCAT_TX_RX_SIZE;
use crate::EtherCATController;
use crate::EtherCATState;
use crate::EtherCATThreadResponseChannel;
use crate::EthercatErr;
use crate::MAX_SUBDEVICES;
use crate::Mailbox;
use crate::MasterTxRxConfig;
use crate::OpCycleError;
use crate::OpCycleFailure;
use crate::PDI_LEN;
use crate::PDU_STORAGE;
use crate::Producer;
use crate::RtOptimizationConfig;
use crate::TripleBufProducer;
use crate::al_diagnostics::EtherCATTransition;
use crate::ethercrab_impl::ConfiguredWatchdog;
use crate::ethercrab_impl::WatchdogBusCoverage;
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
use crate::get_async_runtime;
use crate::op_cycle::OpFailureLimits;
use crate::op_cycle::OpFailureTracker;
use crate::op_cycle::OpStateAtomics;
use crate::op_cycle::OpStateSnapshot;
use crate::op_cycle::PermanentSubdeviceLockout;
use crate::op_cycle::SubdeviceOpState;
use crate::op_cycle::compute_rescued_retries;
use crate::op_cycle::compute_subdevice_op_mask;
use crate::op_cycle::drain_recovery_events;
use crate::op_cycle::is_retryable;
use crate::op_cycle::read_carrier_down;
use crate::op_cycle::service_op_recovery;
use crate::op_recovery::OpRecoveryConfig;
use crate::op_recovery::OpRecoveryTracker;
use crate::op_recovery::SubdeviceIdentity;
use crate::sdo::SdoType;
use crate::send_response;
use crate::set_current_thread_rt_priority;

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

struct OpStartupState {
    group: OpGroup,
    dc_pi_state: DcFramePiState,
}

struct SafeOpWarmupContext<'a, 'dev> {
    maindevice: &'a MainDevice<'dev>,
    spinner: SpinSleeper,
    cycle_time_ns: i64,
}

struct PreopWatchdogState<'a> {
    explicit_addresses: &'a mut Vec<u16>,
    configured: &'a mut Vec<ConfiguredWatchdog>,
}

struct SubdeviceTable {
    identities: [SubdeviceIdentity; MAX_SUBDEVICES],
    addresses: [u16; MAX_SUBDEVICES],
    count: usize,
}

struct OpLoopContext<'a, 'dev> {
    maindevice: &'a MainDevice<'dev>,
    spinner: SpinSleeper,
    table: SubdeviceTable,
    carrier_path: Option<PathBuf>,
    cycle_time_ns: i64,
    pdu_timeout: Duration,
}

struct OpRampState {
    recovery: OpRecoveryTracker,
    started: Instant,
    not_all_op_cycles: u32,
}

struct OpLoopState {
    is_all_op: bool,
    dc_frame_pi_state: DcFramePiState,
    failure_tracker: OpFailureTracker,
    op_state: SubdeviceOpState,
    op_recovery: OpRecoveryTracker,
    ramp: OpRampState,
}

enum OpCycleStep {
    Process(TxRxResponse<MAX_SUBDEVICES, CycleInfo>),
    RetryAfterSleep,
    FatalTxRx {
        error: ethercrab::error::Error,
        consecutive_failures: u32,
    },
    FatalThreadExited(String),
}

enum OpRampStatus {
    ReachedAllOp,
    StillRamping,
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

impl EtherCATController<Arc<Mailbox>, TripleBufProducer> {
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
        let mut group: Option<PreopGroup> = None;
        let mut group_preop_pdi_dc: Option<PreopPdiDcGroup> = None;
        let mut group_op: Option<OpGroup> = None;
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

                    if let Some(interface) = self.interface.clone() {
                        if let Some(reason) = self.take_tx_rx_thread_exit() {
                            return Err(EthercatErr::TxRxThreadExited(reason));
                        }
                        if maindevice.is_none() {
                            let tx_rx_thread;
                            (maindevice, tx_rx_thread) = setup_tx_rx_thread(
                                interface,
                                self.current_config.realtime_optimizations.clone(),
                                self.current_config.tx_rx_config.clone(),
                                self.current_config.pdu_timeout,
                            );
                            self.tx_rx_thread = Some(tx_rx_thread);
                        }
                        let rt = get_async_runtime();
                        let maindev = maindevice
                            .as_ref()
                            .expect("maindevice initialized before Init -> PreOp transition");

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
                                    ChannelResponse::ChangeState(Err(err)),
                                );
                                continue;
                            }
                        });

                        let mut i = 0;
                        let mut subdevice_guard = rt.block_on(self.subdevices.lock());
                        for subdevice in group
                            .as_ref()
                            .expect("group populated immediately after init_single_group")
                            .iter(maindev)
                        {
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
                        self.watchdog_bus_coverage = WatchdogBusCoverage::Partial;
                        self.op_mask_stale_threshold = crate::op_cycle::OP_MASK_STALE_THRESHOLD;
                        self.state.store(EtherCATState::PreOp.into(), Relaxed);
                        send_response(msg.response_channel, ChannelResponse::ChangeState(Ok(())));
                    }
                }
                EtherCATState::PreOp => {
                    let maindev = maindevice
                        .as_ref()
                        .expect("maindevice must exist while in PreOp");
                    let res = self.handle_preop(group, maindev, spinner)?;
                    match res {
                        PreopResult::Preop(preop_group) => group = Some(preop_group),
                        PreopResult::PreopPdiDc(preop_pdi_dc) => {
                            group = None;
                            group_preop_pdi_dc = Some(preop_pdi_dc);
                        }
                    }
                }
                EtherCATState::PreopPdi => {
                    let maindev = maindevice
                        .as_ref()
                        .expect("maindevice must exist while in PreopPdi");
                    let startup = self.handle_preop_pdi(group_preop_pdi_dc, maindev, spinner)?;
                    group_op = Some(startup.group);
                    dc_frame_pi_state = startup.dc_pi_state;
                    group_preop_pdi_dc = None;
                    continue;
                }

                EtherCATState::Op => {
                    let maindevice = maindevice
                        .as_ref()
                        .expect("maindevice must exist while in Op");
                    return futures::executor::block_on(self.handle_op(
                        group_op,
                        maindevice,
                        spinner,
                        dc_frame_pi_state,
                    ));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn handle_preop(
        &mut self,
        group_opt: Option<PreopGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<PreopResult, EthercatErr> {
        let mut group = group_opt.expect("PreOp state always holds a PreopGroup");
        let rt = get_async_runtime();
        rt.block_on(self.service_diagnostic_request(maindevice));
        let Ok(msg) = self.rx_channel.try_recv() else {
            return Ok(PreopResult::Preop(group));
        };

        let mut watchdogs = PreopWatchdogState {
            explicit_addresses: &mut self.explicit_watchdog_addresses,
            configured: &mut self.configured_watchdogs,
        };
        let Some(op_request) = handle_channel_requests(msg, maindevice, &mut group, &mut watchdogs)
        else {
            return Ok(PreopResult::Preop(group));
        };
        self.pending_state_change = Some(op_request);

        self.configure_preop_watchdogs(&group, maindevice);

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
        Ok(PreopResult::PreopPdiDc(group_preop_pdi_dc))
    }

    fn configure_preop_watchdogs(&mut self, group: &PreopGroup, maindevice: &MainDevice<'_>) {
        let total_subdevices = group.iter(maindevice).count();
        let Some(default_watchdog) = self.current_config.default_sync_manager_watchdog else {
            self.watchdog_bus_coverage =
                if total_subdevices > 0 && self.configured_watchdogs.len() >= total_subdevices {
                    WatchdogBusCoverage::Complete
                } else {
                    WatchdogBusCoverage::Partial
                };
            return;
        };

        let result = apply_default_sync_manager_watchdogs(
            group,
            maindevice,
            default_watchdog,
            &self.explicit_watchdog_addresses,
            &mut self.configured_watchdogs,
        );
        let Ok(()) = result.inspect_err(|err| {
            tracing::warn!(
                error = %err,
                duration_ms = default_watchdog.as_millis() as u64,
                "failed to apply default SyncManager watchdogs in PreOp; continuing with partial coverage"
            );
        }) else {
            self.watchdog_bus_coverage = WatchdogBusCoverage::Partial;
            return;
        };
        self.watchdog_bus_coverage = WatchdogBusCoverage::Complete;
    }

    fn handle_preop_pdi(
        &mut self,
        group_opt: Option<PreopPdiDcGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<OpStartupState, EthercatErr> {
        let rt = get_async_runtime();
        let group = group_opt.expect("PreopPdi state always holds a PreopPdiDcGroup");

        // Probe SafeOp watchdog acceptance before running the DC alignment exchange so a
        // 0x001F fallback never stalls between `next_cycle_wait` and `into_safe_op` / warmup.
        if !self.configured_watchdogs.is_empty() {
            let outcome =
                probe_safeop_with_watchdog_fallback(maindevice, &mut self.configured_watchdogs);
            if let Some(reason) = self.take_tx_rx_thread_exit() {
                return Err(EthercatErr::TxRxThreadExited(reason));
            }
            self.watchdog_bus_coverage = self.watchdog_bus_coverage.after_probe(outcome);
            self.op_mask_stale_threshold = compute_effective_stale_threshold(
                &self.configured_watchdogs,
                self.watchdog_bus_coverage,
                self.op_mask_stale_threshold,
            );
        }

        // Needs to run at least once immediately before SafeOp + DC warmup for phase alignment.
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

        let dc_pi_state = self.run_safeop_dc_warmup(&group, maindevice, spinner)?;
        self.populate_subdevice_pdo_offsets(&group, maindevice);

        let group_op = rt.block_on(self.guard(
            EtherCATTransition::SafeOpToOpRequest,
            maindevice,
            group.request_into_op(maindevice),
        ))?;
        self.state.store(EtherCATState::Op.into(), Relaxed);
        Ok(OpStartupState {
            group: group_op,
            dc_pi_state,
        })
    }

    fn run_safeop_dc_warmup(
        &mut self,
        group: &SubDeviceGroup<
            MAX_SUBDEVICES,
            PDI_LEN,
            ethercrab::DefaultLock,
            ethercrab::subdevice_group::SafeOp,
            HasDc,
        >,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<DcFramePiState, EthercatErr> {
        let rt = get_async_runtime();
        let mut dc_pi_state = DcFramePiState::default();
        let warmup_ctx = SafeOpWarmupContext {
            maindevice,
            spinner,
            cycle_time_ns: self.current_config.target_cycle_time_us as i64 * 1000,
        };
        let warmup_started = Instant::now();
        let mut warmup_failures: u32 = 0;
        let mut is_all_safe = false;

        for _ in 0..SAFEOP_DC_WARMUP_CYCLES {
            let cycle_start = Instant::now();
            is_all_safe = rt
                .block_on(group.tx_rx_dc(maindevice))
                .map(|res| {
                    warmup_failures = 0;
                    self.calc_frame_timing(
                        cycle_start,
                        &res.extra,
                        &mut dc_pi_state,
                        warmup_ctx.cycle_time_ns,
                    );
                    spinner.sleep_until(self.next_cycle);
                    res.is_in_state(SubDeviceState::SafeOp)
                })
                .or_else(|err| {
                    self.handle_safeop_warmup_error(
                        &warmup_ctx,
                        cycle_start,
                        &mut warmup_failures,
                        err,
                    )
                })?;
        }

        if !is_all_safe {
            return rt.block_on(self.record(
                EtherCATTransition::PreOpPdiToSafeOp,
                maindevice,
                warmup_started,
                Err::<DcFramePiState, _>("not all subdevices remained in SafeOp after DC warmup"),
            ));
        }

        Ok(dc_pi_state)
    }

    fn handle_safeop_warmup_error(
        &mut self,
        ctx: &SafeOpWarmupContext<'_, '_>,
        cycle_start: Instant,
        warmup_failures: &mut u32,
        err: ethercrab::error::Error,
    ) -> Result<bool, EthercatErr> {
        if let Some(reason) = self.take_tx_rx_thread_exit() {
            return Err(EthercatErr::TxRxThreadExited(reason));
        }
        *warmup_failures = warmup_failures.saturating_add(1);
        if is_retryable(&err) && *warmup_failures <= 10 {
            self.next_cycle = cycle_start + Duration::from_nanos(ctx.cycle_time_ns as u64);
            ctx.spinner.sleep_until(self.next_cycle);
            // Reset `is_all_safe` to false so a failure on the final warmup cycle cannot enter OP.
            return Ok(false);
        }
        get_async_runtime().block_on(self.record(
            EtherCATTransition::TxRx(EtherCATState::PreopPdi),
            ctx.maindevice,
            cycle_start,
            Err::<bool, _>(err),
        ))
    }

    fn populate_subdevice_pdo_offsets(
        &self,
        group: &SubDeviceGroup<
            MAX_SUBDEVICES,
            PDI_LEN,
            ethercrab::DefaultLock,
            ethercrab::subdevice_group::SafeOp,
            HasDc,
        >,
        maindevice: &MainDevice<'_>,
    ) {
        let mut rx_offset = 0;
        let mut tx_offset = 0;
        let mut subdevice_guard = get_async_runtime().block_on(self.subdevices.lock());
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
    }

    async fn handle_op(
        &mut self,
        group_opt: Option<OpGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
        dc_frame_pi_state: DcFramePiState,
    ) -> Result<(), EthercatErr> {
        let group = group_opt.expect("Op state always holds an OpGroup");
        let carrier_path = self
            .interface
            .as_deref()
            .map(|iface| PathBuf::from(format!("/sys/class/net/{iface}/carrier")));
        let ctx = OpLoopContext {
            maindevice,
            spinner,
            table: collect_subdevice_table(&group, maindevice),
            carrier_path,
            cycle_time_ns: self.current_config.target_cycle_time_us as i64 * 1000,
            pdu_timeout: self.current_config.pdu_timeout,
        };
        let mut state = OpLoopState {
            is_all_op: false,
            dc_frame_pi_state,
            failure_tracker: OpFailureTracker::new(OpFailureLimits {
                required_stable_cycles: self
                    .current_config
                    .op_recovery
                    .stable_cycles_before_recovery,
                max_consecutive_failures: self.current_config.max_consecutive_tx_rx_failures,
                max_failure_duration: self.current_config.max_consecutive_failure_duration,
                op_mask_stale_threshold: self.op_mask_stale_threshold,
            }),
            op_state: SubdeviceOpState::default(),
            op_recovery: OpRecoveryTracker::new(self.current_config.op_recovery),
            ramp: OpRampState {
                recovery: OpRecoveryTracker::new(OpRecoveryConfig {
                    window: Duration::from_secs(30),
                    ..self.current_config.op_recovery
                }),
                started: Instant::now(),
                not_all_op_cycles: 0,
            },
        };

        loop {
            let cycle_start = Instant::now();
            let step = group
                .tx_rx_dc(maindevice)
                .await
                .map(|response| {
                    self.handle_op_tx_rx_success(&ctx, &mut state, cycle_start, &response);
                    OpCycleStep::Process(response)
                })
                .unwrap_or_else(|error| {
                    self.handle_op_tx_rx_error(&ctx, &mut state, cycle_start, error)
                });

            let response = match step {
                OpCycleStep::Process(response) => response,
                OpCycleStep::RetryAfterSleep => {
                    self.finish_failed_op_cycle(ctx.spinner, cycle_start, ctx.cycle_time_ns);
                    continue;
                }
                OpCycleStep::FatalThreadExited(reason) => {
                    tracing::error!("TX/RX thread stopped in OP: {reason}");
                    return Err(EthercatErr::TxRxThreadExited(reason));
                }
                OpCycleStep::FatalTxRx {
                    error,
                    consecutive_failures,
                } => {
                    // Record AL snapshot in transition_log; return typed TxRxFailed below.
                    let _ = self
                        .record(
                            EtherCATTransition::TxRx(EtherCATState::Op),
                            ctx.maindevice,
                            cycle_start,
                            Err::<(), _>(error),
                        )
                        .await;
                    return Err(EthercatErr::TxRxFailed {
                        error,
                        consecutive_failures,
                    });
                }
            };

            self.calc_frame_timing(
                cycle_start,
                &response.extra,
                &mut state.dc_frame_pi_state,
                ctx.cycle_time_ns,
            );

            if !state.is_all_op {
                let ramp_status = self
                    .step_op_ramp_cycle(&ctx, &mut state, &response, cycle_start)
                    .await?;
                if matches!(ramp_status, OpRampStatus::StillRamping) {
                    continue;
                }
                state.is_all_op = true;
            }

            self.observe_op_subdevices(&ctx, &mut state, &response, cycle_start)
                .await?;

            self.publish_inputs_to_buffer(&group, ctx.maindevice);
            self.inputs_ready.store(true, Relaxed);

            // Inside the window already reserved for the client side, so a
            // register read costs the cycle nothing it was going to use.
            self.service_op_idle_window(&ctx, &mut state, cycle_start)
                .await?;

            // This gives the client side time to look at the inputs and write outputs
            // Might be a bit too tight if running < 125us but at that point it isnt really stable anyways
            ctx.spinner
                .sleep_until(self.next_cycle - Duration::from_nanos(10000));
            self.consume_outputs_from_buffer(&group, ctx.maindevice);
            ctx.spinner.sleep_until(self.next_cycle);
            let elapsed_us = cycle_start.elapsed().as_micros() as u64;
            self.cycle_time_us.store(elapsed_us, Relaxed);
            self.increment_cycle();
            self.inputs_ready.store(false, Relaxed);
        }
    }

    fn handle_op_tx_rx_success(
        &self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        cycle_start: Instant,
        response: &TxRxResponse<MAX_SUBDEVICES, CycleInfo>,
    ) {
        let now = Instant::now();
        let rescued_retries =
            compute_rescued_retries(now.saturating_duration_since(cycle_start), ctx.pdu_timeout);
        if rescued_retries > 0 {
            let carrier_down = ctx.carrier_path.as_deref().is_some_and(read_carrier_down);
            // Client handle may have dropped its receiver; telemetry send failure is non-fatal.
            let _ = self.op_error_tx.send(OpCycleError {
                cycle: self.cycle.load(Ordering::Acquire),
                failure: OpCycleFailure::RescuedRetry,
                consecutive_failures: 0,
                failure_duration: Duration::ZERO,
                fatal: false,
                rescued_retries,
                carrier_down,
            });
        }
        if let Some(recovery) = state.failure_tracker.record_success(now) {
            tracing::debug!(
                recovered_after_failures = recovery.failed_cycles,
                outage_ms = recovery.outage_ms,
                all_op = response.all_op(),
                "cyclic EtherCAT exchange resumed after failure streak"
            );
            state.dc_frame_pi_state.integral = 0;
        }
    }

    fn handle_op_tx_rx_error(
        &mut self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        cycle_start: Instant,
        error: ethercrab::error::Error,
    ) -> OpCycleStep {
        let now = Instant::now();
        let outcome = state
            .failure_tracker
            .record_failure(cycle_start, now, &error);
        let carrier_down = ctx.carrier_path.as_deref().is_some_and(read_carrier_down);
        if outcome.mark_op_mask_stale {
            SubdeviceOpState::mark_stale(&self.all_subdevices_operational, &self.subdevice_op_mask);
        }

        // A dead TX/RX thread only shows up here as timeouts or a lack of frame slots.
        if let Some(reason) = self.take_tx_rx_thread_exit() {
            // Client handle may have dropped its receiver; telemetry send failure is non-fatal.
            let _ = self.op_error_tx.send(OpCycleError {
                cycle: self.cycle.load(Ordering::Acquire),
                failure: OpCycleFailure::TxRxThreadExited(reason.clone()),
                consecutive_failures: outcome.consecutive_failures,
                failure_duration: outcome.failure_duration,
                fatal: true,
                rescued_retries: 0,
                carrier_down,
            });
            return OpCycleStep::FatalThreadExited(reason);
        }

        // Client handle may have dropped its receiver; telemetry send failure is non-fatal.
        let _ = self.op_error_tx.send(OpCycleError {
            cycle: self.cycle.load(Ordering::Acquire),
            failure: OpCycleFailure::TxRx(error),
            consecutive_failures: outcome.consecutive_failures,
            failure_duration: outcome.failure_duration,
            fatal: outcome.fatal,
            rescued_retries: 0,
            carrier_down,
        });
        if outcome.fatal {
            return OpCycleStep::FatalTxRx {
                error,
                consecutive_failures: outcome.consecutive_failures,
            };
        }

        OpCycleStep::RetryAfterSleep
    }

    fn finish_failed_op_cycle(
        &mut self,
        spinner: SpinSleeper,
        cycle_start: Instant,
        cycle_time_ns: i64,
    ) {
        self.next_cycle = cycle_start + Duration::from_nanos(cycle_time_ns as u64);
        spinner.sleep_until(self.next_cycle);
        let elapsed_us = cycle_start.elapsed().as_micros() as u64;
        self.cycle_time_us.store(elapsed_us, Relaxed);
        self.increment_cycle();
    }

    async fn step_op_ramp_cycle(
        &mut self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        response: &TxRxResponse<MAX_SUBDEVICES, CycleInfo>,
        cycle_start: Instant,
    ) -> Result<OpRampStatus, EthercatErr> {
        let addresses = &ctx.table.addresses[..ctx.table.count];
        let identities = &ctx.table.identities[..ctx.table.count];

        if response.all_op() {
            let op_mask = compute_subdevice_op_mask(&response.subdevice_states, addresses);
            let mut subdevice_guard = self.subdevices.lock().await;
            for i in 0..self.subdevice_count.load(Relaxed) {
                subdevice_guard[i as usize].initialized = true;
            }
            self.subdevice_op_mask.store(op_mask, Relaxed);
            self.all_subdevices_operational.store(true, Relaxed);
            drop(subdevice_guard);
            state.ramp.not_all_op_cycles = 0;
            if let Some(response_channel) = self.pending_state_change.take() {
                send_response(response_channel, ChannelResponse::ChangeState(Ok(())));
            }
            return Ok(OpRampStatus::ReachedAllOp);
        }

        if state.ramp.not_all_op_cycles >= OP_RAMP_RECOVERY_START_CYCLE {
            self.service_op_ramp_recovery(
                ctx,
                state,
                &response.subdevice_states,
                identities,
                cycle_start,
            )
            .await?;
        }

        ctx.spinner.sleep_until(self.next_cycle);
        self.cycle_time_us
            .store(cycle_start.elapsed().as_micros() as u64, Relaxed);
        state.ramp.not_all_op_cycles += 1;

        if state.ramp.not_all_op_cycles >= self.current_config.op_ramp_grace_cycles {
            self.record(
                EtherCATTransition::OpRamp,
                ctx.maindevice,
                state.ramp.started,
                Err::<(), _>(format!(
                    "not all subdevices reached OP within {} cycles",
                    state.ramp.not_all_op_cycles
                )),
            )
            .await?;
        }
        Ok(OpRampStatus::StillRamping)
    }

    async fn service_op_ramp_recovery(
        &self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        subdevice_states: &[SubDeviceState],
        identities: &[SubdeviceIdentity],
        cycle_start: Instant,
    ) -> Result<(), EthercatErr> {
        let addresses = &ctx.table.addresses[..ctx.table.count];
        state
            .ramp
            .recovery
            .observe_states(subdevice_states, identities, cycle_start);
        if let Some(lockout) = drain_recovery_events(&mut state.ramp.recovery, addresses, true) {
            return Err(self
                .abort_on_permanent_lockout(
                    ctx,
                    EtherCATTransition::OpRamp,
                    state.ramp.started,
                    lockout,
                )
                .await);
        }
        if state.ramp.recovery.has_active_work() && state.failure_tracker.is_stable_for_recovery() {
            service_op_recovery(
                &mut state.ramp.recovery,
                ctx.maindevice,
                addresses,
                cycle_start,
            )
            .await;
            if let Some(lockout) = drain_recovery_events(&mut state.ramp.recovery, addresses, true)
            {
                return Err(self
                    .abort_on_permanent_lockout(
                        ctx,
                        EtherCATTransition::OpRamp,
                        state.ramp.started,
                        lockout,
                    )
                    .await);
            }
        }
        Ok(())
    }

    async fn observe_op_subdevices(
        &self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        response: &TxRxResponse<MAX_SUBDEVICES, CycleInfo>,
        cycle_start: Instant,
    ) -> Result<(), EthercatErr> {
        let addresses = &ctx.table.addresses[..ctx.table.count];
        let identities = &ctx.table.identities[..ctx.table.count];
        let all_op = state.op_state.observe_and_publish(
            &OpStateSnapshot {
                states: &response.subdevice_states,
                addresses,
                all_op: response.all_op(),
                now: cycle_start,
            },
            &OpStateAtomics {
                all_operational: &self.all_subdevices_operational,
                op_mask: &self.subdevice_op_mask,
            },
        );
        if !all_op || state.op_recovery.has_non_idle_slots() {
            state
                .op_recovery
                .observe_states(&response.subdevice_states, identities, cycle_start);
            if let Some(lockout) = drain_recovery_events(&mut state.op_recovery, addresses, false) {
                return Err(self
                    .abort_on_permanent_lockout(
                        ctx,
                        EtherCATTransition::TxRx(EtherCATState::Op),
                        cycle_start,
                        lockout,
                    )
                    .await);
            }
        }
        Ok(())
    }

    async fn service_op_idle_window(
        &self,
        ctx: &OpLoopContext<'_, '_>,
        state: &mut OpLoopState,
        cycle_start: Instant,
    ) -> Result<(), EthercatErr> {
        let did_diag_io = self.service_diagnostic_request(ctx.maindevice).await;
        if did_diag_io
            || !state.op_recovery.has_active_work()
            || !state.failure_tracker.is_stable_for_recovery()
        {
            return Ok(());
        }
        let addresses = &ctx.table.addresses[..ctx.table.count];
        service_op_recovery(
            &mut state.op_recovery,
            ctx.maindevice,
            addresses,
            cycle_start,
        )
        .await;
        if let Some(lockout) = drain_recovery_events(&mut state.op_recovery, addresses, false) {
            return Err(self
                .abort_on_permanent_lockout(
                    ctx,
                    EtherCATTransition::TxRx(EtherCATState::Op),
                    cycle_start,
                    lockout,
                )
                .await);
        }
        Ok(())
    }

    async fn abort_on_permanent_lockout(
        &self,
        ctx: &OpLoopContext<'_, '_>,
        transition: EtherCATTransition,
        started: Instant,
        lockout: PermanentSubdeviceLockout,
    ) -> EthercatErr {
        let device_address = lockout.device_address.unwrap_or(0);
        let reason = format!(
            "{} (state={:?}, error_flag={}, status_code={:?})",
            lockout.reason, lockout.state, lockout.error_flag, lockout.status_code
        );
        let carrier_down = ctx.carrier_path.as_deref().is_some_and(read_carrier_down);

        // Client handle may have dropped its receiver; telemetry send failure is non-fatal.
        let _ = self.op_error_tx.send(OpCycleError {
            cycle: self.cycle.load(Ordering::Acquire),
            failure: OpCycleFailure::TxRx(ethercrab::error::Error::StateTransition),
            consecutive_failures: 1,
            failure_duration: Duration::ZERO,
            fatal: true,
            rescued_retries: 0,
            carrier_down,
        });

        // Record AL snapshot in transition_log before returning typed SubdeviceLockedOut.
        let _ = self
            .record(
                transition,
                ctx.maindevice,
                started,
                Err::<(), _>(reason.clone()),
            )
            .await;

        EthercatErr::SubdeviceLockedOut {
            device_address,
            reason,
        }
    }

    fn publish_inputs_to_buffer(&mut self, group: &OpGroup, maindevice: &MainDevice<'_>) {
        let Some(buffer) = self.input_producer.input_buffer_mut() else {
            return;
        };
        let mut current_offset = 0;
        for subdevice in group.iter(maindevice) {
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

    fn consume_outputs_from_buffer(&mut self, group: &OpGroup, maindevice: &MainDevice<'_>) {
        let Some(full_buffer) = self.output_consumer.read() else {
            return;
        };
        let mut current_offset = 0;
        for subdevice in group.iter(maindevice) {
            let mut output = subdevice.outputs_raw_mut();
            let len = output.len();
            output.copy_from_slice(&full_buffer[current_offset..current_offset + len]);
            current_offset += len;
        }
        self.output_consumer.finish_read();
    }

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
        let subdevices_meta: Vec<DcSyncSubdeviceMeta> = group_preop_pdi
            .iter(main_device)
            .map(|s| {
                let address = s.configured_address();
                let poll_diff = should_poll_dc_sync_diff(s.dc_support(), address, dc_ref_address);
                DcSyncSubdeviceMeta {
                    address,
                    name: s.name().to_string(),
                    poll_diff,
                }
            })
            .collect();
        let mut sync_state = DcStaticSyncState::new(subdevices_meta.len());
        let mut readings = Vec::with_capacity(subdevices_meta.len());

        loop {
            if let Some(reason) = self.take_tx_rx_thread_exit() {
                return Err(EthercatErr::TxRxThreadExited(reason));
            }
            if started.elapsed() >= DC_STATIC_SYNC_TIMEOUT {
                return rt.block_on(self.record_dc_static_sync_timeout(
                    main_device,
                    started,
                    &sync_state,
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
                if poll_dc_static_sync_window(
                    &group_preop_pdi,
                    main_device,
                    &subdevices_meta,
                    &mut readings,
                    &mut sync_state,
                ) {
                    break;
                }
            }
            spinner.sleep_until(deadline);
        }
        Ok(group_preop_pdi)
    }

    async fn record_dc_static_sync_timeout(
        &self,
        main_device: &MainDevice<'_>,
        started: Instant,
        sync_state: &DcStaticSyncState,
    ) -> Result<PreopPdiNoDcGroup, EthercatErr> {
        let err_suffix = sync_state
            .last_error
            .as_deref()
            .map(|e| format!(", last_error={e}"))
            .unwrap_or_default();
        let deviation_display = sync_state
            .last_max_deviation
            .map_or_else(|| "none".to_string(), |dev| format!("{dev}ns"));
        self.record(
            EtherCATTransition::ConfigureDcSync,
            main_device,
            started,
            Err::<PreopPdiNoDcGroup, _>(format!(
                "dc_static_sync timed out after {}s (valid_samples={}, last_max_deviation={deviation_display}{err_suffix})",
                DC_STATIC_SYNC_TIMEOUT.as_secs(),
                sync_state.valid_samples,
            )),
        )
        .await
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
        let Some(opt) = &self.current_config.realtime_optimizations else {
            return Ok(());
        };
        let id = core_affinity::CoreId {
            id: opt.ethercat_loop_thread_core,
        };
        set_current_thread_rt_priority(opt.ethercat_loop_thread_priority);
        core_affinity::set_for_current(id);
        if opt.lock_memory {
            let flags = MCL_CURRENT | MCL_FUTURE;
            let result = unsafe { mlockall(flags) };
            if result != 0 {
                return Err(EthercatErr::MemoryLock(result));
            }
        }
        Ok(())
    }

    fn calc_frame_timing(
        &mut self,
        cycle_start: Instant,
        cycle_info: &CycleInfo,
        state: &mut DcFramePiState,
        cycle_time_ns: i64,
    ) {
        let period_ns = compute_dc_frame_period_ns(cycle_info.dc_system_time, state, cycle_time_ns);
        self.dc_system_time_ns
            .store(cycle_info.dc_system_time, Relaxed);
        self.next_cycle = cycle_start + Duration::from_nanos(period_ns);
    }

    fn increment_cycle(&self) {
        if self.cycle.load(Ordering::Acquire) == u64::MAX {
            self.cycle.store(0, Ordering::Release);
        } else {
            self.cycle.fetch_add(1, Ordering::Release);
        }
    }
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
            if let Some(opt) = opt {
                let id = core_affinity::CoreId {
                    id: opt.ethercat_io_thread_core,
                };
                set_current_thread_rt_priority(opt.ethercat_io_thread_priority);
                core_affinity::set_for_current(id);
                #[cfg(target_os = "linux")]
                if let Some(irq_core) = opt.pin_irq_core
                    && let Err(e) = set_irq_affinity(&interface, irq_core as u32)
                {
                    tracing::warn!("set_irq_affinity failed, performance may be degraded: {e}");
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
            // Allow 2 retries (3 attempts total) so single-frame drops or non-RT startup jitter
            // spikes do not abort transitions; with the 25 ms default pdu_timeout worst-case
            // lost-frame latency stays at 75 ms (below the 100 ms Beckhoff SM watchdog).
            retry_behaviour: RetryBehaviour::Count(2),
            dc_static_sync_iterations: 10_000,
        },
    ));
    (maindevice, tx_rx_thread)
}

/// Handle a request in PreOp. Returns the response channel of an accepted request to go to OP,
/// which is answered once the transition has finished.
fn handle_channel_requests(
    msg: ChannelRequest,
    maindev: &MainDevice<'_>,
    preop_group: &mut PreopGroup,
    watchdogs: &mut PreopWatchdogState<'_>,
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
            let res = enable_dc_sync(preop_group, maindev, device_address);
            send_response(
                msg.response_channel,
                ChannelResponse::EnableDCSync0Response(res),
            );
            None
        }
        ChannelRequests::EnableDCSync01(device_address, sync1_period) => {
            let res = enable_dc_sync01(preop_group, maindev, device_address, sync1_period);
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
                        ConfiguredWatchdog::record_explicit_override(
                            watchdogs.configured,
                            watchdogs.explicit_addresses,
                            tracked,
                        );
                    });
            send_response(
                msg.response_channel,
                ChannelResponse::SetSyncManagerWatchdogResponse(res),
            );
            None
        }
        ChannelRequests::ConfigureOversampling(device_address, oversampling_settings) => {
            let res = configure_oversampling(
                preop_group,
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

fn collect_subdevice_table(group: &OpGroup, maindevice: &MainDevice<'_>) -> SubdeviceTable {
    let mut identities = [SubdeviceIdentity::default(); MAX_SUBDEVICES];
    let mut addresses = [0u16; MAX_SUBDEVICES];
    let mut count = 0usize;
    for (i, subdevice) in group.iter(maindevice).enumerate() {
        if i >= MAX_SUBDEVICES {
            break;
        }
        let ident = subdevice.identity();
        identities[i] = SubdeviceIdentity {
            vendor_id: ident.vendor_id,
            product_id: ident.product_id,
        };
        addresses[i] = subdevice.configured_address();
        count = i + 1;
    }
    SubdeviceTable {
        identities,
        addresses,
        count,
    }
}

fn compute_dc_frame_period_ns(
    dc_system_time: u64,
    state: &mut DcFramePiState,
    cycle_time_ns: i64,
) -> u64 {
    const PGAIN: f64 = 0.01;
    const IGAIN: f64 = 0.00002;
    if cycle_time_ns <= 0 {
        return 0;
    }
    // Send the frame 50% into the SYNC1 period; saturate when dc_system_time == 0 (e.g.
    // after a DC reference clock power-cycle returns WKC=0) and reduce modulo in u64 before
    // casting to i64 so high-bit DC timestamps never flip sign.
    let sync_offset_ns: i64 = cycle_time_ns / 2;
    let period_u64 = cycle_time_ns as u64;
    state.delta = (dc_system_time.saturating_sub(sync_offset_ns as u64) % period_u64) as i64;
    if state.delta > sync_offset_ns {
        state.delta -= cycle_time_ns;
    }
    state.error = -state.delta;
    state.integral = state.integral.saturating_add(state.error);
    let offsettime = ((state.error as f64 * PGAIN) + (state.integral as f64 * IGAIN)) as i64;
    cycle_time_ns
        .saturating_add(offsettime.clamp(-cycle_time_ns, cycle_time_ns))
        .max(0) as u64
}

fn poll_dc_static_sync_window(
    group_preop_pdi: &PreopPdiNoDcGroup,
    main_device: &MainDevice<'_>,
    subdevices_meta: &[DcSyncSubdeviceMeta],
    readings: &mut Vec<DcDiffSample>,
    sync_state: &mut DcStaticSyncState,
) -> bool {
    let rt = get_async_runtime();
    readings.clear();
    for (index, subdevice) in group_preop_pdi.iter(main_device).enumerate() {
        let Some(meta) = subdevices_meta.get(index) else {
            break;
        };
        if !meta.poll_diff {
            continue;
        }
        let reading =
            rt.block_on(subdevice.register_read::<u32>(RegisterAddress::DcSystemTimeDifference));
        readings.push(DcDiffSample { index, reading });
    }

    sync_state.record_window(readings, |idx, err| {
        subdevices_meta.get(idx).map_or_else(
            || format!("subdevice #{idx}: {err}"),
            |meta| format!("subdevice {:#06x} ({}): {err}", meta.address, meta.name),
        )
    })
}

struct DcSyncSubdeviceMeta {
    address: u16,
    name: String,
    poll_diff: bool,
}

struct DcDiffSample {
    index: usize,
    reading: Result<u32, ethercrab::error::Error>,
}

enum DcDiffRead<'a> {
    Sample(i32),
    Unsupported,
    TransportError(&'a ethercrab::error::Error),
}

struct DcWindowStats {
    max_deviation: u32,
    sampled_devices: usize,
    had_read_error: bool,
}

fn should_poll_dc_sync_diff(
    support: ethercrab::DcSupport,
    configured_address: u16,
    dc_ref_address: Option<u16>,
) -> bool {
    support.enhanced() && Some(configured_address) != dc_ref_address
}

fn classify_dc_diff_read(result: &Result<u32, ethercrab::error::Error>) -> DcDiffRead<'_> {
    result.as_ref().map_or_else(
        |err| {
            // ESCs without register 0x092C (DcSystemTimeDifference) answer with WorkingCounter=0.
            if matches!(err, ethercrab::error::Error::WorkingCounter { .. }) {
                DcDiffRead::Unsupported
            } else {
                DcDiffRead::TransportError(err)
            }
        },
        |&value| {
            let sign_bit = 1u32 << 31;
            let diff = if value >= sign_bit {
                -((value & !sign_bit) as i32)
            } else {
                value as i32
            };
            DcDiffRead::Sample(diff)
        },
    )
}

struct DcStaticSyncState {
    averages: Vec<ExponentialMovingAverage>,
    valid_samples: u32,
    last_max_deviation: Option<u32>,
    last_error: Option<String>,
}

impl DcStaticSyncState {
    fn new(subdevice_count: usize) -> Self {
        let mut averages = Vec::with_capacity(subdevice_count);
        for _ in 0..subdevice_count {
            averages.push(
                ExponentialMovingAverage::new(64)
                    .expect("EMA period 64 is strictly greater than zero"),
            );
        }
        Self {
            averages,
            valid_samples: 0,
            last_max_deviation: None,
            last_error: None,
        }
    }

    fn record_transport_error(&mut self, msg: String) {
        self.last_error = Some(msg);
    }

    fn record_window(
        &mut self,
        samples: &[DcDiffSample],
        err_context: impl Fn(usize, &ethercrab::error::Error) -> String,
    ) -> bool {
        let mut stats = DcWindowStats {
            max_deviation: 0,
            sampled_devices: 0,
            had_read_error: false,
        };

        for sample in samples {
            self.record_sample(sample, &mut stats, &err_context);
        }

        if stats.had_read_error {
            return false;
        }
        self.valid_samples = self.valid_samples.saturating_add(1);
        self.last_max_deviation = Some(stats.max_deviation);
        self.last_error = None;
        self.valid_samples >= DC_STATIC_SYNC_MIN_SAMPLES
            && (stats.sampled_devices == 0 || stats.max_deviation < 300)
    }

    fn record_sample(
        &mut self,
        sample: &DcDiffSample,
        stats: &mut DcWindowStats,
        err_context: &impl Fn(usize, &ethercrab::error::Error) -> String,
    ) {
        match classify_dc_diff_read(&sample.reading) {
            DcDiffRead::Sample(diff) => self.record_ema_diff(sample.index, diff, stats),
            DcDiffRead::Unsupported => {}
            DcDiffRead::TransportError(err) => {
                stats.had_read_error = true;
                self.last_error = Some(err_context(sample.index, err));
            }
        }
    }

    fn record_ema_diff(&mut self, index: usize, diff: i32, stats: &mut DcWindowStats) {
        let Some(avg) = self.averages.get_mut(index) else {
            return;
        };
        stats.sampled_devices += 1;
        let ema_next = avg.next(diff as f64);
        stats.max_deviation = stats.max_deviation.max(ema_next.abs() as u32);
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

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use ethercrab::DcSupport;
    use ethercrab::error::Error;
    use ethercrab::error::TimeoutError;

    use super::DC_STATIC_SYNC_MIN_SAMPLES;
    use super::DcDiffSample;
    use super::DcFramePiState;
    use super::DcStaticSyncState;
    use super::compute_dc_frame_period_ns;
    use super::panic_message;
    use super::should_poll_dc_sync_diff;

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let payload = catch_unwind(|| panic!("static message"))
            .expect_err("static panic must be caught by catch_unwind");
        assert_eq!(panic_message(payload.as_ref()), "static message");

        let payload = catch_unwind(|| panic!("formatted {}", 42))
            .expect_err("formatted panic must be caught by catch_unwind");
        assert_eq!(panic_message(payload.as_ref()), "formatted 42");

        let payload = catch_unwind(|| std::panic::panic_any(7u32))
            .expect_err("non-string panic must be caught by catch_unwind");
        assert_eq!(panic_message(payload.as_ref()), "non-string panic payload");
    }

    #[test]
    fn compute_dc_frame_period_handles_zero_high_bit_and_invalid_cycle_times() {
        let mut state = DcFramePiState::default();
        let cycle_time_ns = 1_000_000;

        // dc_system_time == 0 happens when the DC reference clock power-cycles (FRMW WKC=0).
        let period_ns = compute_dc_frame_period_ns(0, &mut state, cycle_time_ns);
        assert_eq!(period_ns, 1_000_000);
        assert_eq!(state.delta, 0);
        assert_eq!(state.error, 0);

        let late_period = compute_dc_frame_period_ns(10_000_700_000, &mut state, cycle_time_ns);
        assert!(late_period < 1_000_000);
        assert_eq!(state.delta, 200_000);

        // High-bit DC timestamps must reduce modulo in u64 without sign flip across bit 63.
        let mut high_state = DcFramePiState::default();
        let max_period = compute_dc_frame_period_ns(u64::MAX, &mut high_state, cycle_time_ns);
        assert_eq!(high_state.delta, 51_615);
        assert!((-500_000..=500_000).contains(&high_state.delta));
        assert!(max_period < 1_000_000);

        let mut boundary_state = DcFramePiState::default();
        let _ =
            compute_dc_frame_period_ns(0x8000_0000_0007_a11f, &mut boundary_state, cycle_time_ns);
        assert_eq!(boundary_state.delta, -224_193);
        let _ =
            compute_dc_frame_period_ns(0x8000_0000_0007_a120, &mut boundary_state, cycle_time_ns);
        assert_eq!(boundary_state.delta, -224_192);

        // Non-positive cycle times return 0 without div-by-zero or clamp panics.
        for bad_cycle in [0, -1, -1_000_000, i64::MIN] {
            let mut bad_state = DcFramePiState::default();
            assert_eq!(
                compute_dc_frame_period_ns(1_000_000, &mut bad_state, bad_cycle),
                0
            );
        }

        // Large positive cycle times saturate integral and period addition without overflow panics.
        for large_cycle in [i64::MAX / 2 + 1000, i64::MAX] {
            let mut large_state = DcFramePiState::default();
            for _ in 0..10 {
                let period = compute_dc_frame_period_ns(u64::MAX, &mut large_state, large_cycle);
                assert!(period <= i64::MAX as u64);
            }
        }
    }

    #[test]
    fn dc_static_sync_skips_ref_and_wkc_unsupported_and_converges_on_signed_diffs() {
        let dc_ref = Some(0x1000);
        assert!(!should_poll_dc_sync_diff(
            DcSupport::RefOnly,
            0x1000,
            dc_ref
        ));
        assert!(!should_poll_dc_sync_diff(DcSupport::Bits64, 0x1000, dc_ref));
        assert!(!should_poll_dc_sync_diff(DcSupport::None, 0x1001, dc_ref));
        assert!(should_poll_dc_sync_diff(DcSupport::Bits64, 0x1002, dc_ref));
        assert!(should_poll_dc_sync_diff(DcSupport::Bits32, 0x1004, dc_ref));

        let mut state = DcStaticSyncState::new(5);
        assert_eq!(state.last_max_deviation, None);
        for window in 1..=DC_STATIC_SYNC_MIN_SAMPLES {
            let samples = [
                DcDiffSample {
                    index: 2,
                    reading: Err(Error::WorkingCounter {
                        expected: 1,
                        received: 0,
                    }),
                },
                DcDiffSample {
                    index: 3,
                    reading: Ok(40),
                },
                DcDiffSample {
                    index: 4,
                    reading: Ok((1u32 << 31) | 50),
                },
                // Out-of-bounds index must be ignored cleanly rather than panicking.
                DcDiffSample {
                    index: 99,
                    reading: Ok(10),
                },
            ];
            let converged = state.record_window(&samples, |idx, err| format!("{idx}: {err}"));
            assert_eq!(converged, window == DC_STATIC_SYNC_MIN_SAMPLES);
        }
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES);
        assert!(
            state
                .last_max_deviation
                .is_some_and(|deviation| deviation < 300)
        );
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn dc_static_sync_rejects_high_negative_deviation_and_transport_timeouts() {
        let mut state = DcStaticSyncState::new(2);
        for _ in 0..DC_STATIC_SYNC_MIN_SAMPLES {
            let samples = [DcDiffSample {
                index: 0,
                reading: Ok((1u32 << 31) | 500),
            }];
            assert!(!state.record_window(&samples, |idx, err| format!("{idx}: {err}")));
        }
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES);
        assert!(
            state
                .last_max_deviation
                .is_some_and(|deviation| deviation >= 300)
        );

        let timeout_samples = [DcDiffSample {
            index: 1,
            reading: Err(Error::Timeout(TimeoutError::Pdu)),
        }];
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

        let clean_samples = [DcDiffSample {
            index: 1,
            reading: Ok(20),
        }];
        assert!(state.record_window(&clean_samples, |idx, err| format!("{idx}: {err}")));
        assert_eq!(state.valid_samples, DC_STATIC_SYNC_MIN_SAMPLES + 1);
        assert_eq!(state.last_error, None);
    }
}
