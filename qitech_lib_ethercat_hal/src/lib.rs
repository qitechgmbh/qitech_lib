// Lets the derive macros' `::qitech_lib_ethercat_hal::...` paths resolve inside this crate too.
extern crate self as qitech_lib_ethercat_hal;
pub mod al_diagnostics;
pub mod controller;
pub mod debugging;
pub mod device;
pub mod ecat_channel_impl;
pub mod error;
pub(crate) mod ethercrab_impl;
pub mod helpers;
pub mod interface_discovery;
pub mod io;
mod op_cycle;
pub mod op_recovery;
pub mod pdo;
pub mod sdo;
pub mod shared_config;

use al_diagnostics::{TransitionLog, TransitionReport};
pub use error::{ChannelError, DeviceError, Error, EthercatErr, InterfaceError, PdoError};
use ethercrab::PduStorage;
pub use op_recovery::OpRecoveryConfig;
use sdo::{SdoIndex, SdoReadRequest, SdoRequest};
use std::cell::UnsafeCell;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, OnceLock, mpsc::Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex;
use triple_buffer::{Input, Output};
// Re-exported so crates defining their own devices only need this crate: the derive macros, and
// `bitvec`, whose types appear in `EthercatDevice` and in the derive output.
use crate::device::Module;
pub use bitvec;
pub use qitech_lib_ethercat_hal_derive::{EthercatDevice, PdoObject, RxPdo, TxPdo};

// A global, lazily-initialized Runtime
static RUNTIME: OnceLock<Runtime> = OnceLock::new();
fn get_async_runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        Builder::new_current_thread() // Use single-threaded for determinism
            .event_interval(u32::MAX) // Never check I/O drivers automatically based on task ticks
            .global_queue_interval(u32::MAX) // Never check global queues automatically            // Optional: Limit how many events tokio processes before checking IO
            // .max_event_per_tick(64)
            .build()
            .expect("Failed to create Tokio Runtime")
    })
}
pub const BECKHOFF_VENDOR_ID: u32 = 0x2;
pub const WAGO_VENDOR_ID: u32 = 0x21;
pub const ETHERCAT_TX_RX_SIZE: usize = 4096;
pub const MAX_SUBDEVICES: usize = 32;
pub const MAX_PDU_DATA: usize = PduStorage::element_size(512);
pub const MAX_FRAMES: usize = 32;
pub const PDI_LEN: usize = 1024;
pub const BASE_SUBDEVICE_ADDRESS: u16 = 0x1000;

pub(crate) fn subdevice_op_bit(device_address: u16) -> Option<u32> {
    const { assert!(MAX_SUBDEVICES <= 32) };
    let idx = usize::from(device_address.checked_sub(BASE_SUBDEVICE_ADDRESS)?);
    (idx < MAX_SUBDEVICES).then(|| 1u32 << idx)
}

/// Checks whether `device_address` is operational in a snapshot read via `subdevice_op_mask`.
pub fn is_subdevice_operational_in_mask(mask: u32, device_address: u16) -> bool {
    subdevice_op_bit(device_address).is_some_and(|bit| (mask & bit) != 0)
}

static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();
pub struct EtherCATController<C, P>
where
    C: Consumer,
    P: Producer,
{
    cycle: Arc<AtomicU64>,
    cycle_time_us: Arc<AtomicU64>,
    subdevice_count: Arc<AtomicU64>, // maybe a Mailbox<Status> or smth like that makes more sense?
    next_cycle: Instant,
    interface: Option<String>,
    subdevices: Arc<Mutex<[MetaSubdevice; MAX_SUBDEVICES]>>,
    state: Arc<AtomicU8>,
    all_subdevices_operational: Arc<AtomicBool>,
    subdevice_op_mask: Arc<AtomicU32>,
    inputs_ready: Arc<AtomicBool>,
    dc_system_time_ns: Arc<AtomicU64>,
    current_config: MasterConfiguration,
    /// Answered once a requested transition to OP has finished or failed.
    pending_state_change: Option<EtherCATThreadResponseChannel>,
    rx_channel: Receiver<ChannelRequest>,
    /// Separate from `rx_channel` so it can be drained in every state without swallowing a
    /// `ChangeState`/`Shutdown` the current arm cannot honour.
    diagnostic_channel: Receiver<DiagnosticRequest>,
    transition_log: TransitionLog,
    /// Reports failed `tx_rx` cycles in OP to the application
    op_error_tx: Sender<OpCycleError>,
    /// Elapsed failure duration before cached OP masks are cleared to stale
    op_mask_stale_threshold: Duration,
    /// Subdevices with explicit PreOp `set_sync_manager_watchdog` overrides
    explicit_watchdog_addresses: Vec<u16>,
    /// Active SyncManager watchdogs tracked for SafeOp `0x001F` fallback and stale threshold
    configured_watchdogs: Vec<ethercrab_impl::ConfiguredWatchdog>,
    /// Whether all subdevices on the bus were inspected for SyncManager watchdogs
    watchdog_bus_coverage: ethercrab_impl::WatchdogBusCoverage,
    /// Set once the TX/RX thread is spawned on the transition out of Init
    tx_rx_thread: Option<JoinHandle<Result<(), String>>>,
    input_producer: P,
    output_consumer: C,
}

impl<C, P> EtherCATController<C, P>
where
    C: Consumer,
    P: Producer,
{
    pub fn new(
        input: P,
        output: C,
        rx: Receiver<ChannelRequest>,
        diagnostic_channel: Receiver<DiagnosticRequest>,
        interface: Option<String>,
        config: MasterConfiguration,
        cycle: Arc<AtomicU64>,
        cycle_time_us: Arc<AtomicU64>,
        subdevice_count: Arc<AtomicU64>,
        dc_system_time_ns: Arc<AtomicU64>,
        state: Arc<AtomicU8>,
        subdevices: Arc<Mutex<[MetaSubdevice; MAX_SUBDEVICES]>>,
        all_subdevices_operational: Arc<AtomicBool>,
        subdevice_op_mask: Arc<AtomicU32>,
        inputs_ready: Arc<AtomicBool>,
        transition_log: TransitionLog,
        op_error_tx: Sender<OpCycleError>,
    ) -> Self {
        Self {
            cycle,
            cycle_time_us,
            interface,
            subdevice_count,
            next_cycle: std::time::Instant::now(),
            subdevices,
            state,
            pending_state_change: None,
            rx_channel: rx,
            diagnostic_channel,
            transition_log,
            op_error_tx,
            op_mask_stale_threshold: op_cycle::OP_MASK_STALE_THRESHOLD,
            explicit_watchdog_addresses: Vec::new(),
            configured_watchdogs: Vec::new(),
            watchdog_bus_coverage: ethercrab_impl::WatchdogBusCoverage::Partial,
            tx_rx_thread: None,
            input_producer: input,
            output_consumer: output,
            current_config: config,
            all_subdevices_operational,
            subdevice_op_mask,
            dc_system_time_ns,
            inputs_ready,
        }
    }
}

pub trait Consumer {
    fn read(&mut self) -> Option<&[u8]>;
    fn finish_read(&mut self);
}

pub trait Producer {
    fn input_buffer_mut(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]>;
    fn publish(&mut self);
}

unsafe impl Sync for Mailbox {}
unsafe impl Send for Mailbox {}

pub struct Mailbox {
    pub data: UnsafeCell<[u8; ETHERCAT_TX_RX_SIZE]>,
    pub full: AtomicBool,
}

impl Consumer for std::sync::Arc<Mailbox> {
    fn read(&mut self) -> Option<&[u8]> {
        // Cast the shared Arc pointer to a mutable reference to Mailbox
        let ptr = std::sync::Arc::as_ptr(self) as *mut Mailbox;
        unsafe { (&mut *ptr).read() }
    }

    fn finish_read(&mut self) {
        let ptr = std::sync::Arc::as_ptr(self) as *mut Mailbox;
        unsafe {
            (&mut *ptr).finish_read();
        }
    }
}

impl Producer for std::sync::Arc<Mailbox> {
    fn input_buffer_mut(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]> {
        let ptr = std::sync::Arc::as_ptr(self) as *mut Mailbox;
        unsafe { (&mut *ptr).input_buffer_mut() }
    }

    fn publish(&mut self) {
        let ptr = std::sync::Arc::as_ptr(self) as *mut Mailbox;
        unsafe {
            (&mut *ptr).publish();
        }
    }
}

impl Consumer for Mailbox {
    fn read(&mut self) -> Option<&[u8]> {
        // Consumer only reads if `full` is true
        if !self.full.load(Ordering::Acquire) {
            return None;
        }
        unsafe { Some(&*self.data.get()) }
    }

    fn finish_read(&mut self) {
        // We are completely done reading.
        // We store `false` to release the buffer back to the producer.
        self.full.store(false, Ordering::Release);
    }
}

impl Producer for Mailbox {
    fn input_buffer_mut(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]> {
        // Producer only writes if `full` is false
        if self.full.load(Ordering::Acquire) {
            return None;
        }
        unsafe { Some(&mut *self.data.get()) }
    }

    fn publish(&mut self) {
        // We are completely done writing.
        // We store `true` to release the buffer to the consumer.
        self.full.store(true, Ordering::Release);
    }
}

pub struct TripleBufConsumer {
    pub input_consumer: Output<[u8; ETHERCAT_TX_RX_SIZE]>,
}

pub struct TripleBufProducer {
    pub output_producer: Input<[u8; ETHERCAT_TX_RX_SIZE]>,
}

impl Consumer for TripleBufConsumer {
    fn read(&mut self) -> Option<&[u8]> {
        Some(self.input_consumer.read())
    }
    fn finish_read(&mut self) {}
}

impl Producer for TripleBufProducer {
    fn input_buffer_mut(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]> {
        Some(self.output_producer.input_buffer_mut())
    }

    fn publish(&mut self) {
        self.output_producer.publish();
    }
}

pub struct EtherCATAppHandle<C, P>
where
    C: Consumer,
    P: Producer,
{
    pub input_consumer: C,
    pub output_producer: P,
    cycle: Arc<AtomicU64>,
    cycle_time_us: Arc<AtomicU64>,
    next_cycle_us: Arc<AtomicU64>,
    subdevice_count: Arc<AtomicU64>,
    state: Arc<AtomicU8>,
    subdevices: Arc<Mutex<[MetaSubdevice; MAX_SUBDEVICES]>>,
    all_op: Arc<AtomicBool>,
    subdevice_op_mask: Arc<AtomicU32>,
    dc_sys_time: Arc<AtomicU64>,
    inputs_ready: Arc<AtomicBool>,
    transition_log: TransitionLog,
    op_error_rx: Receiver<OpCycleError>,
}

impl<C, P> EtherCATAppHandle<C, P>
where
    C: Consumer,
    P: Producer,
{
    /// Next `tx_rx` failure reported by the controller in OP, if any. Doesn't block.
    pub fn try_recv_op_error(&self) -> Option<OpCycleError> {
        self.op_error_rx.try_recv().ok()
    }

    pub fn check_all_op(&self) -> bool {
        self.all_op.load(Relaxed)
    }

    pub fn subdevice_op_mask(&self) -> u32 {
        self.subdevice_op_mask.load(Relaxed)
    }

    pub fn is_subdevice_operational(&self, device_address: u16) -> bool {
        is_subdevice_operational_in_mask(self.subdevice_op_mask(), device_address)
    }

    pub fn get_dc_sys_time_ns(&self) -> u64 {
        self.dc_sys_time.load(Relaxed)
    }

    pub fn get_inputs(&mut self) -> Option<&[u8]> {
        self.input_consumer.read()
    }

    pub fn finish_read(&mut self) {
        self.input_consumer.finish_read();
    }

    pub fn write_outputs(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]> {
        self.output_producer.input_buffer_mut()
    }

    pub fn send_outputs(&mut self) {
        self.output_producer.publish();
    }

    pub fn get_current_cycle(&self) -> u64 {
        self.cycle.load(Ordering::Acquire)
    }

    pub fn get_cycle_time_us(&self) -> u64 {
        self.cycle_time_us.load(Relaxed)
    }

    pub fn get_next_cycle_us(&self) -> u64 {
        self.next_cycle_us.load(Relaxed)
    }

    pub fn get_subdevice_count(&self) -> u64 {
        self.subdevice_count.load(Relaxed)
    }

    pub fn get_state(&self) -> EtherCATState {
        self.state.load(Relaxed).into()
    }

    pub fn check_inputs_ready(&self) -> bool {
        self.inputs_ready.load(Relaxed)
    }

    pub fn try_get_subdevices_vec_sync(&self) -> Result<Vec<MetaSubdevice>, ChannelError> {
        let unlocked = self.subdevices.blocking_lock();
        let count = self.get_subdevice_count() as usize;
        Ok(unlocked.clone()[0..count].to_vec())
    }

    pub async fn try_get_subdevices_vec(&self) -> Result<Vec<MetaSubdevice>, ChannelError> {
        let unlocked = self.subdevices.lock().await;
        let count = self.get_subdevice_count() as usize;
        Ok(unlocked.clone()[0..count].to_vec())
    }

    /// Every transition attempted so far with the AL status of each subdevice afterwards,
    /// oldest first. Shared state, so it stays readable after the state-machine thread ends.
    pub fn get_transition_reports(&self) -> Vec<TransitionReport> {
        self.transition_log.reports()
    }

    /// The most recent failed transition — i.e. why the master is not in OP.
    pub fn get_last_transition_failure(&self) -> Option<TransitionReport> {
        self.transition_log.last_failure()
    }
}

// Wrapper to easily refactor later on
// `.0` is drained per-state, `.1` in every state.
#[derive(Clone)]
pub struct EtherCATThreadChannel(pub Sender<ChannelRequest>, pub Sender<DiagnosticRequest>);

#[derive(Clone)]
pub struct EtherCATThreadResponseChannel(pub Sender<ChannelResponse>);

pub struct EtherCATControl<C, P>
where
    C: Consumer,
    P: Producer,
{
    channel: EtherCATThreadChannel,
    app_handle: EtherCATAppHandle<C, P>,
    pub join_handle: Option<JoinHandle<Result<(), EthercatErr>>>,
}

impl<C, P> EtherCATControl<C, P>
where
    C: Consumer,
    P: Producer,
{
    /// For driver configuration that still takes the channel (`write_config`, WAGO modules).
    pub fn get_channel(&self) -> EtherCATThreadChannel {
        self.channel.clone()
    }

    pub fn change_state(&self, state: EtherCATState, timeout: Duration) -> Result<(), Error> {
        self.channel.change_state(state, timeout)
    }

    pub fn request_state_change(&self, state: EtherCATState) -> Result<(), ChannelError> {
        self.channel.request_state_change(state)
    }

    pub fn get_state(&self) -> EtherCATState {
        self.app_handle.get_state()
    }

    pub fn check_all_op(&self) -> bool {
        self.app_handle.check_all_op()
    }

    pub fn subdevice_op_mask(&self) -> u32 {
        self.app_handle.subdevice_op_mask()
    }

    pub fn is_subdevice_operational(&self, device_address: u16) -> bool {
        self.app_handle.is_subdevice_operational(device_address)
    }

    /// Next `tx_rx` failure reported by the controller in OP, if any. Doesn't block.
    pub fn try_recv_op_error(&self) -> Option<OpCycleError> {
        self.app_handle.try_recv_op_error()
    }

    pub fn get_subdevice_count(&self) -> u64 {
        self.app_handle.get_subdevice_count()
    }

    pub fn try_get_subdevices_vec_sync(&self) -> Result<Vec<MetaSubdevice>, ChannelError> {
        self.app_handle.try_get_subdevices_vec_sync()
    }

    pub async fn try_get_subdevices_vec(&self) -> Result<Vec<MetaSubdevice>, ChannelError> {
        self.app_handle.try_get_subdevices_vec().await
    }

    pub fn check_inputs_ready(&self) -> bool {
        self.app_handle.check_inputs_ready()
    }

    pub fn get_inputs(&mut self) -> Option<&[u8]> {
        self.app_handle.get_inputs()
    }

    pub fn finish_read(&mut self) {
        self.app_handle.finish_read()
    }

    pub fn write_outputs(&mut self) -> Option<&mut [u8; ETHERCAT_TX_RX_SIZE]> {
        self.app_handle.write_outputs()
    }

    pub fn send_outputs(&mut self) {
        self.app_handle.send_outputs()
    }

    pub fn get_current_cycle(&self) -> u64 {
        self.app_handle.get_current_cycle()
    }

    pub fn get_cycle_time_us(&self) -> u64 {
        self.app_handle.get_cycle_time_us()
    }

    pub fn get_next_cycle_us(&self) -> u64 {
        self.app_handle.get_next_cycle_us()
    }

    pub fn get_dc_sys_time_ns(&self) -> u64 {
        self.app_handle.get_dc_sys_time_ns()
    }

    pub fn sdo_read<T: 'static>(
        &self,
        device_address: u16,
        index: u16,
        sub_index: u8,
    ) -> Result<T, ChannelError>
    where
        T: sdo::EthercatSdoBytes + sdo::EthercatResponseTypedResult,
    {
        self.channel.sdo_read(device_address, index, sub_index)
    }

    pub fn sdo_write<T: 'static>(
        &self,
        device_address: u16,
        index: u16,
        sub_index: u8,
        value: T,
    ) -> Result<(), ChannelError>
    where
        T: ethercrab::EtherCrabWireWrite + sdo::EthercatSdoBytes,
    {
        self.channel
            .sdo_write(device_address, index, sub_index, value)
    }

    pub fn enable_dc_sync0(&self, device_address: u16) -> Result<(), ChannelError> {
        self.channel.enable_dc_sync0(device_address)
    }

    pub fn enable_dc_sync01(
        &self,
        device_address: u16,
        sync1_period: Duration,
    ) -> Result<(), ChannelError> {
        self.channel.enable_dc_sync01(device_address, sync1_period)
    }

    pub fn set_sync_manager_watchdog(
        &self,
        device_address: u16,
        duration: Duration,
    ) -> Result<(), ChannelError> {
        self.channel
            .set_sync_manager_watchdog(device_address, duration)
    }

    pub fn configure_oversampling(
        &self,
        device_address: u16,
        oversampling_settings: Vec<(u16, u16)>,
    ) -> Result<(), ChannelError> {
        self.channel
            .configure_oversampling(device_address, oversampling_settings)
    }

    pub fn set_mut_beckhoff_eeprom_lock_active(
        &self,
        device_address: u16,
    ) -> Result<(), ChannelError> {
        self.channel
            .set_mut_beckhoff_eeprom_lock_active(device_address)
    }

    pub fn bulk_sdo_write(
        &self,
        writes: Vec<SdoRequest>,
        timeout: Duration,
    ) -> Result<Vec<(SdoIndex, ChannelError)>, ChannelError> {
        self.channel.bulk_sdo_write(writes, timeout)
    }

    pub fn write_configuration<Conf: device::Configuration>(
        &self,
        device_address: u16,
        config: &Conf,
        timeout: Duration,
    ) -> Result<Vec<(SdoIndex, ChannelError)>, Error> {
        self.channel
            .write_configuration(device_address, config, timeout)
    }

    pub fn eeprom_read(&self, device_address: u16, word_address: u16) -> Result<u16, ChannelError> {
        self.channel.eeprom_read(device_address, word_address)
    }

    pub fn eeprom_write(
        &self,
        device_address: u16,
        word_address: u16,
        value: u16,
    ) -> Result<(), ChannelError> {
        self.channel
            .eeprom_write(device_address, word_address, value)
    }

    pub fn register_read(
        &self,
        device_address: u16,
        register: impl Into<u16>,
    ) -> Result<u16, ChannelError> {
        self.channel.register_read(device_address, register)
    }

    pub fn al_status_snapshot(
        &self,
    ) -> Result<Vec<al_diagnostics::SubDeviceAlStatus>, ChannelError> {
        self.channel.al_status_snapshot()
    }

    pub fn get_transition_reports(&self) -> Vec<TransitionReport> {
        self.app_handle.get_transition_reports()
    }

    pub fn get_last_transition_failure(&self) -> Option<TransitionReport> {
        self.app_handle.get_last_transition_failure()
    }
}

pub type StdEcatHandle = EtherCATAppHandle<TripleBufConsumer, Arc<Mailbox>>;
pub type StdEcatControl = EtherCATControl<TripleBufConsumer, Arc<Mailbox>>;
pub type StdEcatController = EtherCATController<Arc<Mailbox>, TripleBufProducer>;

/// Metadata for a Subdevice Contains start and end of the given subdevices pdu
#[derive(Clone, Copy)]
pub struct MetaSubdevice {
    pub name: [u8; 128],
    pub product_id: u32,
    pub revision: u32,
    pub vendor: u32,
    /// Bit offset at which the TxPdo starts (end is exclusive). Slice the input image via
    /// `inputs.view_bits::<Lsb0>()[start_tx..end_tx]`, not the byte slice.
    pub start_tx: usize,
    pub end_tx: usize,
    /// Bit offset at which the RxPdo starts (end is exclusive). Slice the output image via
    /// `outputs.view_bits_mut::<Lsb0>()[start_rx..end_rx]`, not the byte slice.
    pub start_rx: usize,
    pub end_rx: usize,
    /// Device address first one would be 0x1000, so 4096
    pub device_address: u16,
    /// `None` for subdevices that can be spoken to directly.
    /// `Some(_)` for devices that are actually modules of another subdevice (e.g. WAGO Terminals).
    pub module_index: Option<u16>,
    pub initialized: bool,
}

impl std::fmt::Debug for MetaSubdevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetaSubdevice")
            .field(
                "name",
                &self.get_name().unwrap_or("<non-uft8-name>".to_string()),
            )
            .field("product_id", &self.product_id)
            .field("revision", &self.revision)
            .field("vendor", &self.vendor)
            .field("start_tx", &self.start_tx)
            .field("end_tx", &self.end_tx)
            .field("start_rx", &self.start_rx)
            .field("end_rx", &self.end_rx)
            .field("device_address", &self.device_address)
            .field("initialized", &self.initialized)
            .finish()
    }
}

impl MetaSubdevice {
    pub fn get_name(&self) -> Result<String, std::string::FromUtf8Error> {
        let trimmed = self
            .name
            .iter()
            .take_while(|&&b| b != b'\0')
            .cloned()
            .collect::<Vec<u8>>();
        Ok(String::from_utf8(trimmed)?)
    }
}

impl Default for MetaSubdevice {
    fn default() -> Self {
        Self {
            name: [0u8; 128],
            product_id: Default::default(),
            revision: Default::default(),
            vendor: Default::default(),
            start_tx: Default::default(),
            end_tx: Default::default(),
            start_rx: Default::default(),
            end_rx: Default::default(),
            device_address: Default::default(),
            module_index: None,
            initialized: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EtherCATState {
    NoInterface = 0,
    Boot = 1,
    Init = 2,
    PreOp = 3,
    PreopPdi = 4,
    Op = 5,
}

impl From<u8> for EtherCATState {
    fn from(value: u8) -> Self {
        match value {
            1 => Self::Boot,
            2 => Self::Init,
            3 => Self::PreOp,
            4 => Self::PreopPdi,
            5 => Self::Op,
            _ => EtherCATState::NoInterface,
        }
    }
}

impl From<EtherCATState> for u8 {
    fn from(value: EtherCATState) -> Self {
        match value {
            EtherCATState::Boot => 1,
            EtherCATState::Init => 2,
            EtherCATState::PreOp => 3,
            EtherCATState::PreopPdi => 4,
            EtherCATState::Op => 5,
            _ => 6,
        }
    }
}

/// A diagnostic read, serviced from any master state.
///
/// Answered with raw `FPRD` reads needing only the `MainDevice`, so unlike [`ChannelRequests`]
/// these do not depend on holding a `SubDeviceGroup`.
#[derive(Debug)]
pub enum DiagnosticRequest {
    RegisterRead {
        device_address: u16,
        register: u16,
        response_channel: Sender<DiagnosticResponse>,
    },
    AlStatusSnapshot {
        response_channel: Sender<DiagnosticResponse>,
    },
}

#[derive(Debug)]
pub enum DiagnosticResponse {
    RegisterReadResponse(Result<u16, ChannelError>),
    AlStatusSnapshotResponse(Vec<al_diagnostics::SubDeviceAlStatus>),
}

#[derive(Debug)]
pub enum ChannelResponse {
    SdoResponseBool(Result<bool, ChannelError>),
    SdoResponseU8(Result<u8, ChannelError>),
    SdoResponseU16(Result<u16, ChannelError>),
    SdoResponseU32(Result<u32, ChannelError>),
    SdoResponseI16(Result<i16, ChannelError>),
    SdoResponseI32(Result<i32, ChannelError>),
    SdoWriteResponse(Result<(), ChannelError>),
    ChangeState(Result<(), EthercatErr>),
    EepromReadResponse(Result<u16, ChannelError>),
    EepromWriteResponse(Result<(), ChannelError>),
    BulkSdoWriteResponse(Vec<(SdoIndex, ChannelError)>),
    EnableDCSync0Response(Result<(), ChannelError>),
    EnableDCSync01Response(Result<(), ChannelError>),
    SetSyncManagerWatchdogResponse(Result<(), ChannelError>),
    ConfigureOversamplingResponse(Result<(), ChannelError>),
}

#[derive(Debug)]
pub enum ChannelRequests {
    BulkSdoWrite(Vec<SdoRequest>),
    SdoWriteRequest(SdoRequest),
    SdoReadRequest(SdoReadRequest),
    ChangeState(EtherCATState),
    // usize in this case is the device_address
    EnableDCSync0(usize),
    Shutdown(),
    EnableDCSync01(usize, Duration),
    SetSyncManagerWatchdog(u16, Duration),
    ConfigureOversampling(usize, Vec<(u16, u16)>),
    EepromRead {
        device_address: u16,
        word_address: u16,
    },
    EepromWrite {
        device_address: u16,
        word_address: u16,
        value: u16,
    },
}

pub struct ChannelRequest {
    pub channel_request: ChannelRequests,
    pub response_channel: EtherCATThreadResponseChannel,
}

/// Driver-agnostic encoder resolution returned from device configuration.
#[derive(Clone, Copy, Debug)]
pub struct EncoderResolution {
    pub increments: u32,
    pub revolutions: u32,
}

impl EncoderResolution {
    fn ratio(&self) -> f64 {
        self.increments as f64 / self.revolutions as f64
    }

    pub fn to_increments(&self, revolutions: f64, residue: &mut f64, is_absolute: bool) -> i32 {
        let f = if is_absolute {
            revolutions * self.ratio()
        } else {
            revolutions * self.ratio() + *residue
        };
        let i = f.floor() as i32;
        *residue = f - i as f64;
        i
    }

    pub fn to_revolutions(&self, increments: i32) -> f64 {
        increments as f64 / self.ratio()
    }

    pub fn rps_to_inc_per_sec(&self, rps: f64) -> u32 {
        (rps * self.ratio()) as u32
    }
}

pub fn send_response(response_channel: EtherCATThreadResponseChannel, response: ChannelResponse) {
    let _res = response_channel.0.send(response);
}

#[cfg(target_os = "linux")]
pub fn set_current_thread_rt_priority(priority: i32) {
    unsafe {
        let thread_id = libc::pthread_self();
        let param = libc::sched_param {
            sched_priority: priority, // 1 to 99
        };

        // SCHED_FIFO is the standard for real-time control loops.
        // It will run until it finishes or is preempted by a higher-priority RT thread.
        let result = libc::pthread_setschedparam(
            thread_id,
            libc::SCHED_FIFO,
            &param as *const libc::sched_param,
        );

        if result != 0 {
            let err = std::io::Error::last_os_error();
            tracing::warn!("Failed to set RT priority: {err}. (Missing CAP_SYS_NICE or root?)");
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn set_current_thread_rt_priority(_priority: i32) {
    tracing::warn!("Real-time scheduling is not available on this platform");
}

#[derive(Debug, Clone)]
pub enum OpCycleFailure {
    /// `tx_rx` returned an error
    TxRx(ethercrab::error::Error),
    /// `tx_rx` succeeded after one or more internal PDU retries (`elapsed >= pdu_timeout`).
    RescuedRetry,
    /// The TX/RX thread has stopped, so no frame goes out again. Always fatal.
    TxRxThreadExited(String),
}

/// Sent to the client for every failed or retry-rescued `tx_rx` in OP.
#[derive(Debug, Clone)]
pub struct OpCycleError {
    /// Value of the cycle counter when the failure happened
    pub cycle: u64,
    pub failure: OpCycleFailure,
    /// Failures in a row, including this one. Reset by the next successful cycle.
    pub consecutive_failures: u32,
    /// Wall-clock duration since the start of the current consecutive failure streak.
    pub failure_duration: Duration,
    /// The controller stops after sending this error
    pub fatal: bool,
    /// Internal PDU retries rescued within a cycle that still returned `Ok` (`0` for hard failures).
    pub rescued_retries: u32,
    /// `true` when `/sys/class/net/<iface>/carrier` reported link-down for this cycle.
    pub carrier_down: bool,
}

/// Which ethercrab TX/RX task the TX/RX thread runs.
// XDP should in theory be most performant, ethercrab has it behind its `xdp` feature
#[derive(Clone, Debug)]
pub enum MasterTxRxConfig {
    /// ethercrab's poll-based `tx_rx_task` on a non-blocking raw socket. Recovers from lost
    /// frames, but a stale or duplicate reply ends it.
    TxRxBlocking,
    /// ethercrab's `tx_rx_task_io_uring`, Linux only (falls back to `TxRxBlocking` elsewhere).
    /// Fewer syscalls per frame, but it waits for a reply to every frame it sent, so one
    /// unanswered frame stalls it for good.
    TxRxIoUring,
    //TX_RX_XDP
}

#[derive(Clone, Debug)]
pub struct DcConfiguration {
    pub start_delay: Duration,
    pub sync0_period: Duration,
    pub sync0_shift: Duration,
    pub target_dc_tick: usize,
}

impl Default for DcConfiguration {
    fn default() -> Self {
        Self {
            start_delay: Duration::from_millis(100),
            sync0_period: Duration::from_micros(1000),
            sync0_shift: Duration::from_micros(500),
            target_dc_tick: 300,
        }
    }
}
#[derive(Clone, Debug)]
pub struct RtOptimizationConfig {
    // Pinning to core 0 also might not be optimal on Linux
    // for optimal performance cores should not be shared,except the irq core
    pub ethercat_loop_thread_core: usize,
    pub ethercat_loop_thread_priority: i32,
    pub ethercat_io_thread_core: usize,
    pub ethercat_io_thread_priority: i32,
    // If none irq is not pinned to a core
    pub pin_irq_core: Option<usize>,
    pub lock_memory: bool,
}

impl Default for RtOptimizationConfig {
    fn default() -> Self {
        Self {
            ethercat_loop_thread_core: Default::default(),
            ethercat_loop_thread_priority: Default::default(),
            ethercat_io_thread_core: Default::default(),
            ethercat_io_thread_priority: Default::default(),
            pin_irq_core: None,
            lock_memory: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MasterConfiguration {
    /// target cycle time in Microseconds
    pub target_cycle_time_us: usize,
    pub tx_rx_config: MasterTxRxConfig,
    pub realtime_optimizations: Option<RtOptimizationConfig>,
    pub dc_config: DcConfiguration,
    pub wkc_mismatch_threshold: u32,
    pub op_ramp_grace_cycles: u32,
    /// Consecutive transient `tx_rx` failures (timeouts, garbled or late replies, no free
    /// frame slot) tolerated in OP. The next one stops the controller. Any other error, and
    /// the TX/RX thread stopping, stop it immediately.
    pub max_consecutive_tx_rx_failures: u32,
    /// Optional wall-clock duration cap for consecutive transient `tx_rx` failures in OP.
    /// When set, a failure streak aborts once `failure_duration >= max_consecutive_failure_duration`
    /// (in addition to the `max_consecutive_tx_rx_failures` count cap).
    pub max_consecutive_failure_duration: Option<Duration>,
    /// Global EtherCrab PDU timeout used for cyclic and non-cyclic exchanges.
    pub pdu_timeout: Duration,
    /// Bounded live `SAFE-OP -> OP` recovery policy in OP.
    pub op_recovery: OpRecoveryConfig,
    /// Optional default SyncManager watchdog (`0x0420`) applied to subdevices before `SafeOp`.
    /// Defaults to `None`, leaving each subdevice at its factory watchdog unless configured.
    /// Subdevices that reject the raised value with AL status `0x001F` automatically revert to
    /// their previously read factory register value.
    pub default_sync_manager_watchdog: Option<Duration>,
}

impl Default for MasterConfiguration {
    fn default() -> Self {
        Self {
            target_cycle_time_us: 1000,
            tx_rx_config: MasterTxRxConfig::TxRxIoUring,
            dc_config: DcConfiguration::default(),
            realtime_optimizations: None,
            wkc_mismatch_threshold: 5,
            op_ramp_grace_cycles: 10000,
            max_consecutive_tx_rx_failures: 5,
            max_consecutive_failure_duration: None,
            pdu_timeout: Duration::from_millis(25),
            op_recovery: OpRecoveryConfig::default(),
            default_sync_manager_watchdog: None,
        }
    }
}

pub fn init_ethercat(
    interface_name: &str,
    config: Option<MasterConfiguration>,
) -> EtherCATControl<TripleBufConsumer, Arc<Mailbox>> {
    use std::sync::atomic::AtomicU8;
    let (tx, rx) = mpsc::channel();
    let (diagnostic_tx, diagnostic_rx) = mpsc::channel();
    let (op_error_tx, op_error_rx) = mpsc::channel();
    let transition_log = TransitionLog::new();
    let mailbox = Arc::new(Mailbox {
        data: [0u8; ETHERCAT_TX_RX_SIZE].into(),
        full: AtomicBool::new(false),
    });
    let cycle: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let cycle_time_us: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let next_cycle_us: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let subdevice_count: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let state: Arc<AtomicU8> = Arc::new(AtomicU8::new(EtherCATState::NoInterface.into()));
    let all_op: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let subdevice_op_mask: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
    let dc_sys_time: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let subdevices: Arc<Mutex<[MetaSubdevice; MAX_SUBDEVICES]>> =
        Arc::new(Mutex::new([MetaSubdevice::default(); MAX_SUBDEVICES]));
    let inputs_ready = Arc::new(AtomicBool::new(false));

    // input refers to ethercat tx
    // which is consumed by clientside code and produced by the controller
    let (input_producer, input_consumer) =
        triple_buffer::triple_buffer(&[0u8; ETHERCAT_TX_RX_SIZE]);

    let mut controller = match config {
        Some(conf) => EtherCATController::new(
            TripleBufProducer {
                output_producer: input_producer,
            },
            mailbox.clone(),
            rx,
            diagnostic_rx,
            Some(interface_name.to_string()),
            conf,
            cycle.clone(),
            cycle_time_us.clone(),
            subdevice_count.clone(),
            dc_sys_time.clone(),
            state.clone(),
            subdevices.clone(),
            all_op.clone(),
            subdevice_op_mask.clone(),
            inputs_ready.clone(),
            transition_log.clone(),
            op_error_tx.clone(),
        ),
        None => EtherCATController::new(
            TripleBufProducer {
                output_producer: input_producer,
            },
            mailbox.clone(),
            rx,
            diagnostic_rx,
            Some(interface_name.to_string()),
            MasterConfiguration::default(),
            cycle.clone(),
            cycle_time_us.clone(),
            subdevice_count.clone(),
            dc_sys_time.clone(),
            state.clone(),
            subdevices.clone(),
            all_op.clone(),
            subdevice_op_mask.clone(),
            inputs_ready.clone(),
            transition_log.clone(),
            op_error_tx.clone(),
        ),
    };

    let app_handle = EtherCATAppHandle {
        input_consumer: TripleBufConsumer { input_consumer },
        output_producer: mailbox,
        cycle,
        cycle_time_us,
        next_cycle_us,
        subdevice_count,
        state,
        subdevices,
        all_op,
        subdevice_op_mask,
        dc_sys_time,
        inputs_ready,
        transition_log,
        op_error_rx,
    };

    let channel: EtherCATThreadChannel = EtherCATThreadChannel(tx, diagnostic_tx);
    let join_handle = std::thread::Builder::new()
        .name("EthercatStateMachine".into())
        .spawn(move || controller.ethercat_state_machine())
        .expect("Failed to spawn thread");
    EtherCATControl {
        channel,
        app_handle,
        join_handle: Some(join_handle),
    }
}

/// Expects coupler_start_tx and rx in bits!
pub fn convert_module_to_meta_ethercat_device(
    module: &Module,
    coupler_start_tx: usize,
    coupler_start_rx: usize,
) -> MetaSubdevice {
    let mut name: [u8; 128] = [0u8; 128];
    let b = module.name.clone().into_bytes();
    name[..b.len()].copy_from_slice(b.as_slice());

    let start_tx = coupler_start_tx + module.tx_offset;
    let end_tx = coupler_start_tx + module.tx_offset + module.tx_size;
    let start_rx = coupler_start_rx + module.rx_offset;
    let end_rx = coupler_start_rx + module.rx_offset + module.rx_size;
    let device = MetaSubdevice {
        name,
        product_id: module.product_id,
        revision: 0x00,
        vendor: module.vendor_id,
        start_tx: start_tx,
        end_tx: end_tx,
        start_rx: start_rx,
        end_rx: end_rx,
        device_address: module.belongs_to_addr,
        module_index: Some(module.slot),
        initialized: true,
    };
    return device;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::MasterConfiguration;
    use super::op_cycle::OP_MASK_STALE_THRESHOLD;

    #[test]
    fn default_pdu_timeout_keeps_three_attempts_below_100ms_sm_watchdog() {
        let cfg = MasterConfiguration::default();
        assert_eq!(cfg.pdu_timeout, Duration::from_millis(25));
        assert!(cfg.pdu_timeout.saturating_mul(3) < OP_MASK_STALE_THRESHOLD);
    }
}
