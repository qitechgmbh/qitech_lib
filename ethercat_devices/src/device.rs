use std::time::{Duration, Instant};

use bitvec::prelude::{BitSlice, Lsb0};

/// Bit-addressable EtherCAT process data.
pub type PdoBits = BitSlice<u8, Lsb0>;

/// Application layer (AL) state of an EtherCAT device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlState {
    Init,
    PreOperational,
    Bootstrap,
    SafeOperational,
    Operational,
}

/// Failure to complete or validate a PDO exchange.
///
/// An error does not imply that the device did not receive the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdoExchangeError {
    Aborted,
    Timeout,
    TransportError,
    InvalidResponse,

    UnexpectedWorkingCounter {
        expected: u16,
        actual: u16,
    },

    /// A state transition interrupted or invalidated the exchange.
    DeviceStateChanged {
        previous: AlState,
        current: AlState,
    },

    /// The device state does not permit the requested exchange.
    DeviceNotReady {
        state: AlState,
    },
}

/// Reference point relating host time to EtherCAT distributed clock time.
#[derive(Debug, Clone, Copy)]
pub struct DcClockMapping {
    pub host_time: Instant,
    pub dc_time_ns: u64,
}

/// Snapshot of the information known about the associated cycle.
///
/// Information may be updated between invocations within the same cycle.
#[derive(Debug, Clone, Copy)]
pub struct CycleContext {
    /// Identifier of the associated cycle.
    pub index: u64,

    /// Configured cycle period.
    pub period: Duration,

    /// Actual cycle start in monotonic host time.
    pub start: Instant,

    /// Distributed clock mapping, if available.
    pub dc_mapping: Option<DcClockMapping>,

    /// Last known application layer state of the device.
    pub device_state: Option<AlState>,
}

/// An EtherCAT device participating in cyclic PDO exchanges.
///
/// Implementations may be stateless or stateful:
///
/// - Stateless implementations provide a view of the RxPDO and TxPDO
///   data, as is typical for simple digital and analog I/O devices.
/// - Stateful implementations maintain internal state and use cyclic
///   PDO exchanges to issue commands, process acknowledgements, and
///   track command execution. Rather than exposing process data directly,
///   they provide a higher-level interface for issuing commands and
///   querying their status.
///
/// Communication directions are relative to the subordinate device:
///
/// - RxPDO: master to device.
/// - TxPDO: device to master.
///
/// # Guarantees
///
/// - Each direction has at most one pre/post pair per cycle.
/// - Each completed pre-hook is followed by exactly one corresponding
///   post-hook during normal runtime operation, including failed and
///   aborted exchanges.
/// - Corresponding hooks receive the same cycle index.
/// - Invocations on the same device instance are mutually exclusive.
/// - Successful results indicate validated communication.
///
/// # Non-guarantees
///
/// - Relative ordering between RxPDO and TxPDO hooks.
/// - Completion of one cycle before another begins.
/// - Participation of both directions in every cycle.
/// - Successful communication or execution of device commands.
/// - Identical contextual information throughout a cycle.
/// - Stable PDO buffer contents or memory locations across invocations.
///
/// # Examples
///
/// Combined exchange:
///
/// ```ignore
/// device.pre_rx(&ctx, rx_pdo);
/// device.pre_tx(&ctx);
///
/// // Exchange RxPDO and TxPDO.
///
/// device.post_rx(&ctx, Ok(()));
/// device.post_tx(&ctx, Ok(tx_pdo));
/// ```
///
/// Independent exchanges:
///
/// ```ignore
/// device.pre_rx(&ctx, rx_pdo);
/// // Exchange RxPDO.
/// device.post_rx(&ctx, Ok(()));
///
/// device.pre_tx(&ctx);
/// // Exchange TxPDO.
/// device.post_tx(&ctx, Ok(tx_pdo));
/// ```
///
/// Failed exchange:
///
/// ```ignore
/// device.pre_rx(&ctx, rx_pdo);
/// device.pre_tx(&ctx);
///
/// // Exchange times out.
///
/// device.post_rx(&ctx, Err(PdoExchangeError::Timeout));
/// device.post_tx(&ctx, Err(PdoExchangeError::Timeout));
/// ```
pub trait EthercatDevice {
    /// Populates outgoing process data with the current device state.
    ///
    /// The initial contents of `pdo` are unspecified.
    ///
    /// Prepared data must not be assumed to have been transmitted successfully.
    /// Instead, the result of transmittion needs to be checked in [EthercatDevice::post_rx].
    ///
    /// If the device only communicates other via Tx, ie. device to master, this method can be left empty.
    #[allow(unused_variables)]
    fn pre_rx(&mut self, ctx: &CycleContext, pdo: &mut PdoBits) {}

    /// Processes the outcome of the RxPDO exchange.
    ///
    /// Success does not imply command acceptance or execution.
    /// Failure does not imply that the device did not receive the data.
    /// In all cases however, the result should be used to update the internal
    /// state as accurately as possible.
    ///
    /// If the device is stateless, i.e. it only represents a high-level view over
    /// the Tx and Rx data, this method can be left empty.
    #[allow(unused_variables)]
    fn post_rx(&mut self, ctx: &CycleContext, result: Result<(), PdoExchangeError>) {}

    /// Prepares device state for the upcoming TxPDO exchange.
    ///
    /// If the device is stateless, i.e. it only represents a high-level view over
    /// the Tx and Rx data, this method can be left empty.
    #[allow(unused_variables)]
    fn pre_tx(&mut self, ctx: &CycleContext) {}

    /// Processes the outcome of the TxPDO exchange and update
    /// internal state in accordance to the process data.
    ///
    /// On successful exchanges, the incoming process data is passed.
    /// On failure, no process data is provided.
    ///
    /// If the device only communicates other via Rx, ie. master to device, this method can be left empty.
    #[allow(unused_variables)]
    fn post_tx(&mut self, ctx: &CycleContext, result: Result<&PdoBits, PdoExchangeError>) {}
}

/// Provides read access to a device's input channels.
///
/// `View` distinguishes between different input representations,
/// such as digital, analog, or raw process data.
/// The default view is `()`.
pub trait InputAccess<View = ()> {
    /// The input representation associated with this view.
    type Inputs: ?Sized;

    /// Returns a reference to the device's inputs.
    fn inputs(&self) -> &Self::Inputs;
}

/// Provides mutable access to a device's output channels.
///
/// `View` distinguishes between different output representations,
/// such as digital, analog, or raw process data.
/// The default view is `()`.
pub trait OutputAccess<View = ()> {
    /// The output representation associated with this view.
    type Outputs: ?Sized;

    /// Returns a mutable reference to the device's outputs,
    /// allowing modification before transmission to the device.
    fn outputs_mut(&mut self) -> &mut Self::Outputs;
}
