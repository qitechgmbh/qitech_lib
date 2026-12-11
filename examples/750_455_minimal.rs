use bitvec::{order::Lsb0, view::BitView};
use qitech_lib_ethercat_hal::{
    DeviceError, EtherCATState, convert_module_to_meta_ethercat_device, init_ethercat,
    io::analog_input::AnalogCurrentInputDevice,
};
use qitech_lib_ethercat_hal_devices::{
    EthercatDevice, IdentifiedDevice, NewEthercatDevice,
    wago_modules::{wago_750_354::Wago750_354, wago_750_455::Wago750_455},
};
use qitech_lib_units::electric_current::milliampere;
use std::{env, time::Duration};

const STATE_CHANGE_TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    let interface = env::args().nth(1).expect("No Interface-name given");
    // Initialize the Bus State: Init
    let mut eth_control = init_ethercat(&interface, None);

    // Transition to PreOp
    eth_control
        .change_state(EtherCATState::PreOp, STATE_CHANGE_TIMEOUT)
        .expect("Failed to go into PreOp");

    // Find devices in Preop
    let subdevices = eth_control.try_get_subdevices_vec_sync().unwrap();
    // Find the Wago 750-354 coupler subdevice
    let coupler_subdev = subdevices
        .iter()
        .find(|s| Wago750_354::identity().matches(s))
        .expect("No Wago 750-354 coupler found on the bus");

    // Devices connected to 750-354 are not actual ethercat terminals and are commonly called "modules"
    let modules = eth_control
        .get_channel()
        .get_modules(coupler_subdev.device_address, coupler_subdev.vendor, None)
        .unwrap();

    eth_control
        .change_state(EtherCATState::Op, STATE_CHANGE_TIMEOUT)
        .expect("Failed to go into OP");

    // Since modules are part of the couplers PDI we need to convert the "modules" into a
    // meta ethercat device first, so they can be handled like any other terminal
    let mut modules_as_subs = modules.iter().map(|module| {
        convert_module_to_meta_ethercat_device(
            module,
            coupler_subdev.start_tx,
            coupler_subdev.start_rx,
        )
    });

    // Then we look for our device, the 750-455
    let wago750_455_sdev = modules_as_subs
        .find(|s| Wago750_455::identity().matches(s))
        .expect("No WAGO_750_455 found on the bus");

    let mut wago750_455 = Wago750_455::new();

    loop {
        if let Some(inputs) = eth_control.get_inputs() {
            let subdevice_inputs =
                &inputs.view_bits::<Lsb0>()[wago750_455_sdev.start_tx..wago750_455_sdev.end_tx];
            wago750_455
                .input(subdevice_inputs)
                .expect("Failed to read Tx PDO");
        }
        eth_control.finish_read();

        let get_current = |port| match wago750_455.get_current(port) {
            Ok(current) => format!("AI-{}:    {:.2} mA", port + 1, current.get::<milliampere>()),
            Err(DeviceError::ChannelFault { .. }) => format!("AI-{}:  Wiring Err", port + 1),
            Err(_) => format!("AI-{}: Unknown Err", port + 1),
        };

        println!(
            "{} | {} | {} | {}",
            get_current(0),
            get_current(1),
            get_current(2),
            get_current(3)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}
