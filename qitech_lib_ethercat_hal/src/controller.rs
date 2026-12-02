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
    AL_CONTROL_OP, AL_CONTROL_SAFEOP_ACK, InspectDecision, OpRecoveryTracker, RecoveryAction,
    RecoveryEvent,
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

const HEALTH_SUMMARY_INTERVAL_CYCLES: u64 = 300_000;
const ESC_REG_RX_ERROR_COUNTERS: u16 = 0x0300;
const ESC_REG_LOST_LINK_COUNTERS: u16 = 0x0310;
const ESC_DIAG_FPRD_TIMEOUT: Duration = Duration::from_millis(2);

#[derive(Default)]
struct DcFramePiState {
    integral: i64,
    error: i64,
    delta: i64,
}

#[derive(Default)]
struct OpHealthWindow {
    window_cycles: u64,
    sum_cycle_time_us: u64,
    max_cycle_time_us: u64,
    total_tx_rx_failures: u64,
    failure_bursts: u32,
    max_burst_failures: u32,
    max_burst_ms: u64,
    op_drop_episodes: u32,
    op_recoveries: u32,
}

impl OpHealthWindow {
    fn record_cycle(&mut self, elapsed_us: u64) {
        self.window_cycles = self.window_cycles.saturating_add(1);
        self.sum_cycle_time_us = self.sum_cycle_time_us.saturating_add(elapsed_us);
        self.max_cycle_time_us = self.max_cycle_time_us.max(elapsed_us);
    }

    fn avg_cycle_time_us(&self) -> u64 {
        self.sum_cycle_time_us
            .checked_div(self.window_cycles)
            .unwrap_or(0)
    }
}

/// Computes an ESC watchdog timeout in microseconds from `0x0400` (WatchdogDivider)
/// and `0x0410`/`0x0420` (PDI/SM Watchdog ticks) per ETG1000.4 (25 MHz base clock).
fn esc_watchdog_timeout_us(divider: u16, ticks: u16) -> u64 {
    if ticks == 0 {
        return 0;
    }
    let tick_ns = (u64::from(divider) + 2) * 40;
    (u64::from(ticks) * tick_ns) / 1000
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EscInventoryStep {
    #[default]
    DlStatus,
    WatchdogDivider,
    PdiWatchdog,
    SmWatchdog,
    DcSyncActive,
    DcSync0CycleTime,
    RxErrors,
    LostLink,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EscInventorySample {
    dl_status: Option<u16>,
    wd_divider: Option<u16>,
    pdi_wd_ticks: Option<u16>,
    sm_wd_ticks: Option<u16>,
    dc_sync_active: Option<u8>,
    dc_sync0_cycle_ns: Option<u32>,
    rx_err: Option<[u8; 8]>,
    lost_link: Option<[u8; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscStepOutcome {
    Continue,
    Completed(EscInventorySample),
    Aborted,
}

#[derive(Clone, Copy, Debug, Default)]
struct EscInventoryScanner {
    subdevice_index: usize,
    step: EscInventoryStep,
    sample: EscInventorySample,
}

impl EscInventoryScanner {
    fn has_remaining(&self, device_count: usize) -> bool {
        self.subdevice_index < device_count
    }

    fn finish_subdevice(&mut self) {
        self.step = EscInventoryStep::DlStatus;
        self.sample = EscInventorySample::default();
        self.subdevice_index = self.subdevice_index.saturating_add(1);
    }

    fn apply_dl_status(&mut self, res: Result<u16, ()>) -> EscStepOutcome {
        match res {
            Ok(val) => {
                self.sample.dl_status = Some(val);
                self.step = EscInventoryStep::WatchdogDivider;
                EscStepOutcome::Continue
            }
            Err(()) => {
                self.finish_subdevice();
                EscStepOutcome::Aborted
            }
        }
    }

    fn advance_non_dl_step(
        &mut self,
        timed_out: bool,
        next: Option<EscInventoryStep>,
    ) -> EscStepOutcome {
        if timed_out {
            self.finish_subdevice();
            return EscStepOutcome::Aborted;
        }
        match next {
            Some(next_step) => {
                self.step = next_step;
                EscStepOutcome::Continue
            }
            None => {
                let completed = self.sample;
                self.finish_subdevice();
                EscStepOutcome::Completed(completed)
            }
        }
    }

    async fn step(&mut self, group: &OpGroup, maindevice: &MainDevice<'_>, timeout: Duration) {
        let Some(subdevice) = group.iter(maindevice).nth(self.subdevice_index) else {
            self.subdevice_index = usize::MAX;
            return;
        };
        let index = self.subdevice_index;
        let addr = subdevice.configured_address();
        let name = subdevice.name();
        let ident = subdevice.identity();
        let failed_step = self.step;

        let outcome = match self.step {
            EscInventoryStep::DlStatus => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::DlStatus.into())
                        .receive::<u16>(maindevice),
                    timeout,
                )
                .await
                .map_err(|_| ());
                self.apply_dl_status(res)
            }
            EscInventoryStep::WatchdogDivider => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::WatchdogDivider.into())
                        .receive::<u16>(maindevice),
                    timeout,
                )
                .await;
                self.sample.wd_divider = res.as_ref().ok().copied();
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::PdiWatchdog),
                )
            }
            EscInventoryStep::PdiWatchdog => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::PdiWatchdog.into())
                        .receive::<u16>(maindevice),
                    timeout,
                )
                .await;
                self.sample.pdi_wd_ticks = res.as_ref().ok().copied();
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::SmWatchdog),
                )
            }
            EscInventoryStep::SmWatchdog => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::SyncManagerWatchdog.into())
                        .receive::<u16>(maindevice),
                    timeout,
                )
                .await;
                self.sample.sm_wd_ticks = res.as_ref().ok().copied();
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::DcSyncActive),
                )
            }
            EscInventoryStep::DcSyncActive => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::DcSyncActive.into())
                        .receive::<u8>(maindevice),
                    timeout,
                )
                .await;
                self.sample.dc_sync_active = res.as_ref().ok().copied();
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::DcSync0CycleTime),
                )
            }
            EscInventoryStep::DcSync0CycleTime => {
                let res = with_op_timeout(
                    Command::fprd(addr, RegisterAddress::DcSync0CycleTime.into())
                        .receive::<u32>(maindevice),
                    timeout,
                )
                .await;
                self.sample.dc_sync0_cycle_ns = res.as_ref().ok().copied();
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::RxErrors),
                )
            }
            EscInventoryStep::RxErrors => {
                let res = with_op_timeout(
                    Command::fprd(addr, ESC_REG_RX_ERROR_COUNTERS).receive::<u64>(maindevice),
                    timeout,
                )
                .await;
                self.sample.rx_err = res.as_ref().ok().copied().map(u64::to_le_bytes);
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    Some(EscInventoryStep::LostLink),
                )
            }
            EscInventoryStep::LostLink => {
                let res = with_op_timeout(
                    Command::fprd(addr, ESC_REG_LOST_LINK_COUNTERS).receive::<u32>(maindevice),
                    timeout,
                )
                .await;
                self.sample.lost_link = res.as_ref().ok().copied().map(u32::to_le_bytes);
                self.advance_non_dl_step(
                    matches!(res, Err(ethercrab::error::Error::Timeout(_))),
                    None,
                )
            }
        };

        match outcome {
            EscStepOutcome::Continue => {}
            EscStepOutcome::Aborted => {
                tracing::warn!(
                    subdevice_index = index,
                    device_address = format_args!("{addr:#06x}"),
                    name,
                    step = ?failed_step,
                    "ethercat subdevice ESC inventory read failed; skipping subdevice"
                );
            }
            EscStepOutcome::Completed(sample) => {
                let sm_wd_us = sample
                    .wd_divider
                    .zip(sample.sm_wd_ticks)
                    .map(|(div, ticks)| esc_watchdog_timeout_us(div, ticks));
                let pdi_wd_us = sample
                    .wd_divider
                    .zip(sample.pdi_wd_ticks)
                    .map(|(div, ticks)| esc_watchdog_timeout_us(div, ticks));

                tracing::info!(
                    subdevice_index = index,
                    device_address = format_args!("{addr:#06x}"),
                    name,
                    vendor_id = format_args!("{:#06x}", ident.vendor_id),
                    product_id = format_args!("{:#010x}", ident.product_id),
                    revision = format_args!("{:#010x}", ident.revision),
                    dl_status = ?sample.dl_status,
                    wd_divider = ?sample.wd_divider,
                    pdi_wd_ticks = ?sample.pdi_wd_ticks,
                    ?pdi_wd_us,
                    sm_wd_ticks = ?sample.sm_wd_ticks,
                    ?sm_wd_us,
                    dc_sync_active = ?sample.dc_sync_active,
                    dc_sync0_cycle_ns = ?sample.dc_sync0_cycle_ns,
                    rx_err = ?sample.rx_err,
                    lost_link = ?sample.lost_link,
                    "ethercat subdevice ESC inventory"
                );
            }
        }
    }
}

fn should_read_al_status_code(al_status: Result<u16, ()>) -> bool {
    let Ok(raw) = al_status else {
        return false;
    };
    let (state, error_flag) = crate::op_recovery::decode_al_status(raw);
    error_flag
        || !matches!(
            state,
            Some(ethercrab::SubDeviceState::Op | ethercrab::SubDeviceState::SafeOp)
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscErrorReadStep {
    DlStatus,
    RxErrors,
    LostLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingEscErrorRead {
    addr: u16,
    reason: &'static str,
    step: EscErrorReadStep,
    dl_status: Option<u16>,
    rx_err: Option<[u8; 8]>,
    lost_link: Option<[u8; 4]>,
}

impl PendingEscErrorRead {
    fn new(addr: u16, reason: &'static str) -> Self {
        Self {
            addr,
            reason,
            step: EscErrorReadStep::DlStatus,
            dl_status: None,
            rx_err: None,
            lost_link: None,
        }
    }

    fn record_dl_status(&mut self, res: Result<u16, ()>) -> bool {
        let Ok(val) = res else {
            return false;
        };
        self.dl_status = Some(val);
        self.step = EscErrorReadStep::RxErrors;
        true
    }

    fn record_rx_err(&mut self, res: Result<[u8; 8], ()>) -> bool {
        let Ok(val) = res else {
            return false;
        };
        self.rx_err = Some(val);
        self.step = EscErrorReadStep::LostLink;
        true
    }

    fn record_lost_link(&mut self, res: Result<[u8; 4], ()>) -> Option<Self> {
        let Ok(val) = res else {
            return None;
        };
        self.lost_link = Some(val);
        Some(*self)
    }
}

async fn step_pending_esc_error_read(
    pending: &mut Option<PendingEscErrorRead>,
    maindevice: &MainDevice<'_>,
    timeout: Duration,
) {
    let Some(mut req) = pending.take() else {
        return;
    };
    match req.step {
        EscErrorReadStep::DlStatus => {
            let res = with_op_timeout(
                Command::fprd(req.addr, RegisterAddress::DlStatus.into())
                    .receive::<u16>(maindevice),
                timeout,
            )
            .await
            .map_err(|_| ());
            if req.record_dl_status(res) {
                *pending = Some(req);
            }
        }
        EscErrorReadStep::RxErrors => {
            let res = with_op_timeout(
                Command::fprd(req.addr, ESC_REG_RX_ERROR_COUNTERS).receive::<u64>(maindevice),
                timeout,
            )
            .await
            .map(u64::to_le_bytes)
            .map_err(|_| ());
            if req.record_rx_err(res) {
                *pending = Some(req);
            }
        }
        EscErrorReadStep::LostLink => {
            let res = with_op_timeout(
                Command::fprd(req.addr, ESC_REG_LOST_LINK_COUNTERS).receive::<u32>(maindevice),
                timeout,
            )
            .await
            .map(u32::to_le_bytes)
            .map_err(|_| ());
            if let Some(done) = req.record_lost_link(res) {
                tracing::warn!(
                    device_address = format_args!("{:#06x}", done.addr),
                    reason = done.reason,
                    dl_status = ?done.dl_status,
                    rx_err = ?done.rx_err,
                    lost_link = ?done.lost_link,
                    "ethercat subdevice ESC error counters snapshot"
                );
            }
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

/// Bounds a cyclic OP exchange without a Tokio runtime; dropping `fut` on expiry releases the PDU slot.
async fn with_op_timeout<T, F>(fut: F, timeout: Duration) -> Result<T, ethercrab::error::Error>
where
    F: std::future::Future<Output = Result<T, ethercrab::error::Error>>,
{
    let fut = std::pin::pin!(fut);
    let timer = std::pin::pin!(smol::Timer::after(timeout));
    match futures::future::select(fut, timer).await {
        futures::future::Either::Left((res, _)) => res,
        futures::future::Either::Right((_, _)) => Err(ethercrab::error::Error::Timeout(
            ethercrab::error::TimeoutError::Pdu,
        )),
    }
}

fn track_op_drop(logged: &mut bool, all_op: bool) -> bool {
    if !all_op && !*logged {
        *logged = true;
        true
    } else if all_op {
        *logged = false;
        false
    } else {
        false
    }
}

fn advance_stable_cycles(current: u32, ok: bool) -> u32 {
    if ok { current.saturating_add(1) } else { 0 }
}

fn should_service_op_recovery(
    has_active_work: bool,
    stable_cycles: u32,
    required_stable_cycles: u32,
) -> bool {
    has_active_work && stable_cycles >= required_stable_cycles
}

async fn service_op_recovery(
    tracker: &mut OpRecoveryTracker,
    pending_esc_error_read: &mut Option<PendingEscErrorRead>,
    maindevice: &MainDevice<'_>,
    subdevice_addresses: &[u16],
    op_pdu_timeout: Duration,
    now: Instant,
) -> bool {
    let Some(action) = tracker.next_action(now) else {
        return false;
    };

    match action {
        RecoveryAction::Inspect { index } => {
            let addr = subdevice_addresses[index];
            let diag_timeout = op_pdu_timeout.min(ESC_DIAG_FPRD_TIMEOUT);
            let status_res = with_op_timeout(
                Command::fprd(addr, RegisterAddress::AlStatus.into()).receive::<u16>(maindevice),
                diag_timeout,
            )
            .await
            .map_err(|_| ());
            let code_res = if should_read_al_status_code(status_res) {
                with_op_timeout(
                    Command::fprd(addr, RegisterAddress::AlStatusCode.into())
                        .ignore_wkc()
                        .receive::<AlStatusCode>(maindevice),
                    diag_timeout,
                )
                .await
                .ok()
            } else {
                None
            };

            match tracker.on_inspect_result(index, status_res, code_res, Instant::now()) {
                InspectDecision::NeedsAck {
                    raw_al_status,
                    status_code,
                } => {
                    if pending_esc_error_read.is_none() {
                        *pending_esc_error_read =
                            Some(PendingEscErrorRead::new(addr, "op_recovery_needs_ack"));
                    }
                    tracing::warn!(
                        device_address = format_args!("{addr:#06x}"),
                        raw_al_status = format_args!("{raw_al_status:#06x}"),
                        ?status_code,
                        "subdevice left OP with error flag; acknowledging AL error"
                    );
                }
                InspectDecision::NeedsOpRequest { raw_al_status } => {
                    tracing::info!(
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
                    if status_res.is_ok() && pending_esc_error_read.is_none() {
                        *pending_esc_error_read =
                            Some(PendingEscErrorRead::new(addr, "op_recovery_locked_out"));
                    }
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
                InspectDecision::RetryLater => {}
            }
        }
        RecoveryAction::WriteAck { index } => {
            let addr = subdevice_addresses[index];
            let res = with_op_timeout(
                Command::fpwr(addr, RegisterAddress::AlControl.into())
                    .send_receive::<u16>(maindevice, AL_CONTROL_SAFEOP_ACK),
                op_pdu_timeout,
            )
            .await;
            match &res {
                Ok(_) => tracing::info!(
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
            let res = with_op_timeout(
                Command::fpwr(addr, RegisterAddress::AlControl.into())
                    .send_receive::<u16>(maindevice, AL_CONTROL_OP),
                op_pdu_timeout,
            )
            .await;
            match &res {
                Ok(_) => tracing::info!(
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
    true
}

/// Whether a failed `tx_rx_dc` may succeed on the next cycle. Errors `tx_rx_dc` can't
/// transiently recover from (state transitions, SDO, EEPROM, socket death) remain fatal.
fn is_retryable(error: &ethercrab::error::Error) -> bool {
    use ethercrab::error::{Error, PduError};
    match error {
        // Lost, late, truncated, or garbled reply during cable wiggle / transient bus glitch
        Error::Timeout(_) | Error::Wire(_) | Error::Internal | Error::WorkingCounter { .. } => true,
        Error::Pdu(
            PduError::Decode
            | PduError::InvalidIndex(_)
            | PduError::Validation(_)
            | PduError::InvalidFrameState
            | PduError::SwapState
            | PduError::TooLong
            | PduError::CreateFrame
            | PduError::Ethernet,
        ) => true,
        // SendFrame, ReceiveFrame and PartialSend end the TX/RX task instead of reaching
        // tx_rx_dc, so they show up as the TX/RX thread exiting
        _ => false,
    }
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

fn dc_static_sync(
    main_device: &MainDevice<'_>,
    group_preop_pdi: PreopPdiNoDcGroup,
    cycle_time: u64,
    spinner: SpinSleeper,
) -> PreopPdiNoDcGroup {
    let rt = get_async_runtime();
    let mut now = Instant::now();
    let mut averages = Vec::new();
    for _ in 0..group_preop_pdi.len() {
        averages.push(ExponentialMovingAverage::new(64).expect("Should never fail"));
    }

    loop {
        let deadline = Instant::now() + Duration::from_micros(cycle_time);
        let _res = rt.block_on(group_preop_pdi.tx_rx_sync_system_time(main_device));
        if now.elapsed() >= Duration::from_millis(25) {
            now = Instant::now();
            let mut max_deviation = 0;
            for (s1, ema) in group_preop_pdi.iter(&main_device).zip(averages.iter_mut()) {
                let diff = match rt
                    .block_on(s1.register_read::<u32>(RegisterAddress::DcSystemTimeDifference))
                {
                    Ok(value) => {
                        let flag = 0b1u32 << 31;
                        if value >= flag {
                            // Strip off negative flag bit and negate value as normal
                            -((value & !flag) as i32)
                        } else {
                            value as i32
                        }
                    }
                    Err(ethercrab::error::Error::WorkingCounter { .. }) => 0,
                    Err(_e) => 0,
                };

                let ema_next = ema.next(diff as f64);
                max_deviation = max_deviation.max(ema_next.abs() as u32);
            }
            if max_deviation < 300 {
                break;
            }
        }
        spinner.sleep_until(deadline);
    }
    return group_preop_pdi;
}

impl EtherCATController<Arc<Mailbox>, TripleBufProducer> {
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

        group_preop_pdi = dc_static_sync(
            maindevice,
            group_preop_pdi,
            self.current_config.target_cycle_time_us as u64,
            spinner,
        );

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
        &self,
        group_opt: Option<PreopPdiDcGroup>,
        maindevice: &MainDevice<'_>,
        spinner: SpinSleeper,
    ) -> Result<OpGroup, EthercatErr> {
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

        // Apply the same logic here
        let now = Instant::now();
        let res = rt.block_on(self.guard(
            EtherCATTransition::TxRx(EtherCATState::PreopPdi),
            maindevice,
            group.tx_rx_dc(maindevice),
        ))?;

        let is_all_safe = res.is_in_state(ethercrab::SubDeviceState::SafeOp);
        if !is_all_safe {
            spinner.sleep_until(now + res.extra.next_cycle_wait);
        }

        if is_all_safe {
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
        };

        let group_op = rt.block_on(self.transition(
            EtherCATTransition::SafeOpToOpRequest,
            maindevice,
            group.request_into_op(maindevice),
        ))?;
        self.state.store(EtherCATState::Op.into(), Relaxed);
        return Ok(group_op);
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
    ) -> Result<(), EthercatErr> {
        let mut dc_frame_pi_state = DcFramePiState::default();
        let mut is_all_op = false;
        let mut not_all_op_cycles: u32 = 0;
        let mut consecutive_failures: u32 = 0;
        let mut first_failure_at: Option<Instant> = None;
        let mut op_drop_logged = false;
        let mut op_lost_since: Option<Instant> = None;
        let mut op_recovery = OpRecoveryTracker::new(self.current_config.op_recovery);
        let mut health = OpHealthWindow::default();
        let mut esc_inventory = EscInventoryScanner::default();
        let mut pending_esc_error_read: Option<PendingEscErrorRead> = None;
        let required_stable_cycles = self
            .current_config
            .op_recovery
            .stable_cycles_before_recovery;
        let mut stable_tx_rx_cycles = required_stable_cycles;
        let ramp_started = Instant::now();
        let cycle_time_ns = self.current_config.target_cycle_time_us as i64 * 1000;
        let op_pdu_timeout = self.current_config.op_pdu_timeout;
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
            // Instant::now() on Almost any modern linux pc compiles down to one instruction if pc is not older than 2006 or so
            let cycle_start = Instant::now();
            let response = match with_op_timeout(group.tx_rx_dc(maindevice), op_pdu_timeout).await {
                Ok(response) => {
                    if consecutive_failures > 0 {
                        let outage_ms = first_failure_at
                            .map(|t| cycle_start.saturating_duration_since(t).as_millis() as u64)
                            .unwrap_or(0);
                        health.max_burst_ms = health.max_burst_ms.max(outage_ms);
                        tracing::info!(
                            recovered_after_failures = consecutive_failures,
                            outage_ms,
                            all_op = response.all_op(),
                            "cyclic EtherCAT exchange resumed after failure streak"
                        );
                        dc_frame_pi_state.integral = 0;
                        consecutive_failures = 0;
                        first_failure_at = None;
                    }
                    stable_tx_rx_cycles = advance_stable_cycles(stable_tx_rx_cycles, true);
                    response
                }
                Err(error) => {
                    if consecutive_failures == 0 {
                        first_failure_at = Some(cycle_start);
                        health.failure_bursts = health.failure_bursts.saturating_add(1);
                    }
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    let failure_duration = first_failure_at.map_or(Duration::ZERO, |t| t.elapsed());
                    health.total_tx_rx_failures = health.total_tx_rx_failures.saturating_add(1);
                    health.max_burst_failures = health.max_burst_failures.max(consecutive_failures);
                    health.max_burst_ms =
                        health.max_burst_ms.max(failure_duration.as_millis() as u64);
                    stable_tx_rx_cycles = advance_stable_cycles(stable_tx_rx_cycles, false);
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
                    health.record_cycle(elapsed_us);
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
                    let mut subdevice_guard = self.subdevices.lock().await;
                    for i in 0..self.subdevice_count.load(Relaxed) {
                        subdevice_guard[i as usize].initialized = true;
                    }
                    self.all_subdevices_operational.store(true, Relaxed);
                    drop(subdevice_guard);
                    not_all_op_cycles = 0;
                    is_all_op = true;
                    tracing::info!(
                        subdevice_count = group_device_count,
                        target_cycle_time_us = self.current_config.target_cycle_time_us,
                        tx_rx_config = ?self.current_config.tx_rx_config,
                        rt_optimizations = self.current_config.realtime_optimizations.is_some(),
                        pdu_timeout_ms = self.current_config.pdu_timeout.as_millis() as u64,
                        op_pdu_timeout_ms = self.current_config.op_pdu_timeout.as_millis() as u64,
                        max_consecutive_tx_rx_failures =
                            self.current_config.max_consecutive_tx_rx_failures,
                        max_consecutive_failure_duration_ms = self
                            .current_config
                            .max_consecutive_failure_duration
                            .map(|d| d.as_millis() as u64),
                        op_recovery_enabled = self.current_config.op_recovery.enabled,
                        op_recovery_max_attempts = self.current_config.op_recovery.max_attempts,
                        op_recovery_max_inspect_retries =
                            self.current_config.op_recovery.max_inspect_retries,
                        op_recovery_stable_cycles =
                            self.current_config.op_recovery.stable_cycles_before_recovery,
                        "EtherCAT master reached all-OP"
                    );
                    if let Some(response_channel) = self.pending_state_change.take() {
                        send_response(response_channel, ChannelResponse::ChangeState(Ok(())));
                    }
                } else {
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
            if track_op_drop(&mut op_drop_logged, all_op) {
                op_lost_since = Some(cycle_start);
                health.op_drop_episodes = health.op_drop_episodes.saturating_add(1);
                tracing::error!(
                    states = ?response.subdevice_states,
                    "one or more EtherCAT subdevices left OP during cyclic exchange"
                );
            } else if all_op && let Some(since) = op_lost_since.take() {
                tracing::info!(
                    not_all_op_ms = cycle_start.saturating_duration_since(since).as_millis() as u64,
                    "all EtherCAT subdevices back in OP"
                );
            }
            if !all_op || op_recovery.has_active_work() {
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
                            health.op_recoveries = health.op_recoveries.saturating_add(1);
                            let addr = subdevice_addresses[index];
                            tracing::info!(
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
            self.service_diagnostic_request(maindevice).await;
            let did_recovery_io = if should_service_op_recovery(
                op_recovery.has_active_work(),
                stable_tx_rx_cycles,
                required_stable_cycles,
            ) {
                service_op_recovery(
                    &mut op_recovery,
                    &mut pending_esc_error_read,
                    maindevice,
                    &subdevice_addresses[..group_device_count],
                    op_pdu_timeout,
                    cycle_start,
                )
                .await
            } else {
                false
            };
            if !did_recovery_io && stable_tx_rx_cycles >= required_stable_cycles {
                let diag_timeout = op_pdu_timeout.min(ESC_DIAG_FPRD_TIMEOUT);
                if pending_esc_error_read.is_some() {
                    step_pending_esc_error_read(
                        &mut pending_esc_error_read,
                        maindevice,
                        diag_timeout,
                    )
                    .await;
                } else if all_op && esc_inventory.has_remaining(group_device_count) {
                    esc_inventory.step(&group, maindevice, diag_timeout).await;
                }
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
            health.record_cycle(elapsed_us);
            if health.window_cycles >= HEALTH_SUMMARY_INTERVAL_CYCLES {
                tracing::info!(
                    cycle = self.cycle.load(Relaxed),
                    all_op,
                    window_cycles = health.window_cycles,
                    avg_cycle_time_us = health.avg_cycle_time_us(),
                    max_cycle_time_us = health.max_cycle_time_us,
                    total_tx_rx_failures = health.total_tx_rx_failures,
                    failure_bursts = health.failure_bursts,
                    max_burst_failures = health.max_burst_failures,
                    max_burst_ms = health.max_burst_ms,
                    op_drop_episodes = health.op_drop_episodes,
                    op_recoveries = health.op_recoveries,
                    "ethercat 5m health summary"
                );
                health = OpHealthWindow::default();
            }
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
                self.inputs_ready.store(false, Relaxed);
                self.state.store(EtherCATState::NoInterface.into(), Relaxed);
                Err(EthercatErr::Panicked(message))
            }
        };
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
                        let tx_rx_thread;
                        (maindevice, tx_rx_thread) = setup_tx_rx_thread(
                            self.interface.clone().expect("Should be some"),
                            self.current_config.realtime_optimizations.clone(),
                            self.current_config.tx_rx_config.clone(),
                            self.current_config.pdu_timeout,
                        );
                        self.tx_rx_thread = Some(tx_rx_thread);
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
                    group_op = Some(self.handle_preop_pdi(
                        group_preop_pdi_dc,
                        maindevice.as_ref().unwrap(),
                        spinner,
                    )?);
                    group_preop_pdi_dc = None;
                }

                EtherCATState::Op => {
                    let maindevice = maindevice.as_ref().unwrap();
                    return futures::executor::block_on(async {
                        self.apply_op_optimizations()?;
                        return Ok(self.handle_op(group_op, maindevice, spinner).await?);
                    });
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EscInventoryScanner, EscInventoryStep, EscStepOutcome, PendingEscErrorRead,
        advance_stable_cycles, esc_watchdog_timeout_us, is_retryable, panic_message,
        should_abort_op_cycle, should_read_al_status_code, should_service_op_recovery,
        track_op_drop, with_op_timeout,
    };
    use std::future::Future;
    use std::panic::catch_unwind;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    struct DropFlagFuture {
        dropped: Arc<AtomicBool>,
    }

    impl Future for DropFlagFuture {
        type Output = Result<(), ethercrab::error::Error>;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }

    impl Drop for DropFlagFuture {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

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
    fn op_timeout_returns_pdu_timeout_under_futures_block_on() {
        futures::executor::block_on(async {
            let started = Instant::now();
            let res = with_op_timeout(
                futures::future::pending::<Result<(), ethercrab::error::Error>>(),
                Duration::from_millis(10),
            )
            .await;
            assert!(matches!(
                res,
                Err(ethercrab::error::Error::Timeout(
                    ethercrab::error::TimeoutError::Pdu
                ))
            ));
            assert!(started.elapsed() < Duration::from_millis(250));
        });
    }

    #[test]
    fn op_timeout_returns_ok_and_propagates_inner_error() {
        futures::executor::block_on(async {
            let ok = with_op_timeout(
                futures::future::ready(Ok::<_, ethercrab::error::Error>(42u32)),
                Duration::from_millis(10),
            )
            .await;
            assert_eq!(ok.unwrap(), 42);

            let err = with_op_timeout(
                futures::future::ready(Err::<u32, _>(ethercrab::error::Error::StateTransition)),
                Duration::from_millis(10),
            )
            .await;
            assert!(matches!(err, Err(ethercrab::error::Error::StateTransition)));
        });
    }

    #[test]
    fn op_timeout_drops_pending_future_on_expiry() {
        futures::executor::block_on(async {
            let dropped = Arc::new(AtomicBool::new(false));
            let res = with_op_timeout(
                DropFlagFuture {
                    dropped: dropped.clone(),
                },
                Duration::from_millis(5),
            )
            .await;
            assert!(matches!(
                res,
                Err(ethercrab::error::Error::Timeout(
                    ethercrab::error::TimeoutError::Pdu
                ))
            ));
            assert!(dropped.load(Ordering::Acquire));
        });
    }

    #[test]
    fn op_timeout_prefers_ready_future_over_zero_timer() {
        futures::executor::block_on(async {
            let res = with_op_timeout(
                futures::future::ready(Ok::<_, ethercrab::error::Error>(7u8)),
                Duration::ZERO,
            )
            .await;
            assert_eq!(res.unwrap(), 7);
        });
    }

    #[test]
    fn op_timeout_error_is_retryable() {
        use ethercrab::error::{Error, PduError, TimeoutError};
        assert!(is_retryable(&Error::Timeout(TimeoutError::Pdu)));
        assert!(is_retryable(&Error::Internal));
        assert!(is_retryable(&Error::WorkingCounter {
            expected: 3,
            received: 1,
        }));
        assert!(is_retryable(&Error::Pdu(PduError::TooLong)));
        assert!(is_retryable(&Error::Pdu(PduError::CreateFrame)));
        assert!(is_retryable(&Error::Pdu(PduError::Ethernet)));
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
    fn esc_watchdog_timeout_us_matches_etg1000_4_defaults() {
        // Default Beckhoff divider = 2498 (100 us/tick), ticks = 1000 -> 100 ms
        assert_eq!(esc_watchdog_timeout_us(2498, 1000), 100_000);
        assert_eq!(esc_watchdog_timeout_us(2498, 0), 0);
        assert_eq!(esc_watchdog_timeout_us(2498, 15_000), 1_500_000);
    }

    #[test]
    fn track_op_drop_logs_once_per_episode() {
        let mut logged = false;
        assert!(!track_op_drop(&mut logged, true));
        assert!(track_op_drop(&mut logged, false));
        assert!(!track_op_drop(&mut logged, false));
        assert!(!track_op_drop(&mut logged, true));
        assert!(track_op_drop(&mut logged, false));
    }

    #[test]
    fn op_recovery_debounce_resets_on_error_and_requires_threshold() {
        let mut stable = 50;
        stable = advance_stable_cycles(stable, false);
        assert_eq!(stable, 0);
        assert!(!should_service_op_recovery(true, stable, 50));

        for _ in 0..49 {
            stable = advance_stable_cycles(stable, true);
            assert!(!should_service_op_recovery(true, stable, 50));
        }

        stable = advance_stable_cycles(stable, true);
        assert_eq!(stable, 50);
        assert!(should_service_op_recovery(true, stable, 50));
        assert!(!should_service_op_recovery(false, stable, 50));
    }

    #[test]
    fn should_read_al_status_code_skips_failed_and_clean_op_or_safeop_reads() {
        assert!(!should_read_al_status_code(Err(())));
        assert!(!should_read_al_status_code(Ok(0x0008)));
        assert!(!should_read_al_status_code(Ok(0x0004)));
        assert!(should_read_al_status_code(Ok(0x0014)));
        assert!(should_read_al_status_code(Ok(0x0002)));
        assert!(should_read_al_status_code(Ok(0x0012)));
    }

    #[test]
    fn esc_inventory_scanner_advances_one_register_per_cycle_and_aborts_on_timeout() {
        let mut scanner = EscInventoryScanner::default();
        assert!(scanner.has_remaining(3));
        assert_eq!(scanner.step, EscInventoryStep::DlStatus);

        assert_eq!(
            scanner.apply_dl_status(Ok(0x0015)),
            EscStepOutcome::Continue
        );
        assert_eq!(scanner.step, EscInventoryStep::WatchdogDivider);

        scanner.sample.wd_divider = Some(2498);
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::PdiWatchdog)),
            EscStepOutcome::Continue
        );
        scanner.sample.pdi_wd_ticks = Some(1000);
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::SmWatchdog)),
            EscStepOutcome::Continue
        );
        scanner.sample.sm_wd_ticks = Some(1000);
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::DcSyncActive)),
            EscStepOutcome::Continue
        );
        // Non-timeout optional register miss keeps None and continues
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::DcSync0CycleTime)),
            EscStepOutcome::Continue
        );
        scanner.sample.dc_sync0_cycle_ns = Some(1_000_000);
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::RxErrors)),
            EscStepOutcome::Continue
        );
        scanner.sample.rx_err = Some([1, 2, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            scanner.advance_non_dl_step(false, Some(EscInventoryStep::LostLink)),
            EscStepOutcome::Continue
        );
        scanner.sample.lost_link = Some([0, 0, 0, 0]);
        let completed = scanner.advance_non_dl_step(false, None);
        let EscStepOutcome::Completed(sample) = completed else {
            panic!("expected completed sample");
        };
        assert_eq!(sample.dl_status, Some(0x0015));
        assert_eq!(sample.wd_divider, Some(2498));
        assert_eq!(sample.dc_sync_active, None);
        assert_eq!(sample.dc_sync0_cycle_ns, Some(1_000_000));
        assert_eq!(scanner.subdevice_index, 1);
        assert_eq!(scanner.step, EscInventoryStep::DlStatus);

        // Mandatory DlStatus read error aborts immediately and advances subdevice index
        assert_eq!(scanner.apply_dl_status(Err(())), EscStepOutcome::Aborted);
        assert_eq!(scanner.subdevice_index, 2);
        assert_eq!(scanner.step, EscInventoryStep::DlStatus);

        // Mid-scan timeout aborts and advances subdevice index
        assert_eq!(
            scanner.apply_dl_status(Ok(0x0015)),
            EscStepOutcome::Continue
        );
        assert_eq!(
            scanner.advance_non_dl_step(true, Some(EscInventoryStep::PdiWatchdog)),
            EscStepOutcome::Aborted
        );
        assert_eq!(scanner.subdevice_index, 3);
        assert!(!scanner.has_remaining(3));
    }

    #[test]
    fn pending_esc_error_read_steps_one_register_per_cycle_and_aborts_on_failure() {
        let mut req = PendingEscErrorRead::new(0x1001, "op_recovery_needs_ack");
        assert!(req.record_dl_status(Ok(0x0015)));
        assert!(req.record_rx_err(Ok([1, 0, 0, 0, 0, 0, 0, 0])));
        let done = req.record_lost_link(Ok([2, 0, 0, 0])).expect("completed");
        assert_eq!(done.addr, 0x1001);
        assert_eq!(done.dl_status, Some(0x0015));
        assert_eq!(done.rx_err, Some([1, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(done.lost_link, Some([2, 0, 0, 0]));

        let mut fail_dl = PendingEscErrorRead::new(0x1002, "op_recovery_locked_out");
        assert!(!fail_dl.record_dl_status(Err(())));

        let mut fail_rx = PendingEscErrorRead::new(0x1003, "op_recovery_needs_ack");
        assert!(fail_rx.record_dl_status(Ok(0x0015)));
        assert!(!fail_rx.record_rx_err(Err(())));
    }
}
