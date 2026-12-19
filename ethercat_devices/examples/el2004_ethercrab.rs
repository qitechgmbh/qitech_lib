//! Blinks the output LEDs of an EL2004 using EtherCrab.
//!
//! Demonstrates the integration of a typed device with an EtherCAT master.
//! Bus configuration, error handling and cycle timing are simplified.
//! Refer to the EtherCrab documentation before using this in production.

use std::{
    thread,
    time::{Duration, Instant},
};

use bitvec::{order::Lsb0, slice::BitSlice};
use ethercrab::{
    Command, MainDevice, MainDeviceConfig, PduStorage, Timeouts,
    std::{ethercat_now, tx_rx_task},
};
use qitech_beckhoff_devices::{CycleContext, EL2004, EthercatDevice, OutputAccess};

const MAX_SUBDEVICES: usize = 16;
const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
const MAX_FRAMES: usize = 16;
const PDI_LEN: usize = 64;
static STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();

const CYCLE_TIME: Duration = Duration::from_millis(50);

/// Application logic operating on typed devices, independent of the
/// EtherCAT master, bus topology and process data layout.
struct App {
    el2004: EL2004,
    ticks: usize,
}

impl App {
    fn new() -> Self {
        Self {
            el2004: EL2004::new(),
            ticks: 0,
        }
    }

    /// Updates the logical output values to produce a repeating LED pattern.
    fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);

        let outputs = self.el2004.outputs_mut().iter_mut().enumerate();
        for (index, output) in outputs {
            *output = (index + 1).is_multiple_of(self.ticks % 4);
        }
    }
}

#[tokio::main]
async fn main() {
    let interface = std::env::args()
        .nth(1)
        .expect("No interface given via cli.");

    let (tx, rx, pdu_loop) = STORAGE.try_split().unwrap();

    let master = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());

    tokio::spawn(tx_rx_task(&interface, tx, rx).unwrap());

    let group = master
        .init_single_group::<MAX_SUBDEVICES, PDI_LEN>(ethercat_now)
        .await
        .expect("INIT -> PRE-OP");

    println!("Discovered {} SubDevices", group.len());

    let group = group.into_op(&master).await.expect("PRE-OP -> OP");

    // Locate the physical device corresponding to the application's EL2004.
    let el2004_sdev = group
        .iter(&master)
        .find(|sub| sub.name() == "EL2004")
        .expect("No EL2004 on the bus");

    // The application requires no EtherCrab-specific initialization.
    let mut app = App::new();

    for cycle in 0..=u64::MAX {
        let cycle_start = Instant::now();

        // Additional broadcast read, independent of the PDO exchange.
        let _ = Command::brd(0x0000)
            .ignore_wkc()
            .receive::<u16>(&master)
            .await;

        // Run the application logic to update the logical device outputs.
        app.tick();

        // Provide cycle metadata to devices that require timing or state
        // information in addition to their process data.
        let ctx = CycleContext {
            index: cycle,
            period: CYCLE_TIME,
            start: cycle_start,
            dc_mapping: None,
            device_state: None,
        };

        {
            // Encode the application's logical outputs into the device's
            // raw receive PDO, using the device-specific process data layout.
            let mut outputs_raw = el2004_sdev.outputs_raw_mut();
            let pdo = BitSlice::<_, Lsb0>::from_slice_mut(&mut outputs_raw);
            app.el2004.pre_rx(&ctx, pdo);

            // The remaining RX/TX hooks are not needed for *this* device.
        }

        group.tx_rx(&master).await.expect("TX/RX");

        thread::sleep(CYCLE_TIME.saturating_sub(cycle_start.elapsed()))
    }
}
