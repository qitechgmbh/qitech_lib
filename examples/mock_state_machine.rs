use bitvec::{order::Lsb0, slice::BitSlice};
use qitech_lib_ethercat_hal::{
    EtherCATState, MetaSubdevice, init_ethercat_with, io::digital_input::DigitalInputDevice,
    mock::MockMaster,
};
use qitech_lib_ethercat_hal_devices::{
    EthercatDevice, IdentifiedDevice, NewEthercatDevice, beckhoff_modules::el1002::EL1002,
};
use std::{env, time::Duration};

const STATE_CHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// This example runs the EtherCAT state machine on a mock master, so it needs no hardware.
/// Apart from `init_ethercat_with`, it is the same as an application on a real bus.
///
/// It mirrors the inputs of the EL1002 onto the output terminal. Flip the inputs over the
/// unix socket, given as the first argument:
/// `echo "set in 0x1000 0 0x03" | socat - UNIX-CONNECT:/tmp/qitech_mock.sock`
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let socket_path = env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/qitech_mock.sock".to_string());

    // The bus: an EL1002 with its first input on, and a plain 8 bit output terminal
    let mut master = MockMaster::new();
    master.listen(&socket_path)?;
    println!("listening on {socket_path}");
    let el1002_address = master.add_subdevice(MetaSubdevice {
        vendor: EL1002::identity().vendor,
        product_id: EL1002::identity().product,
        revision: EL1002::identity().revisions[0],
        end_tx: 1,
        ..Default::default()
    });

    master.add_subdevice(MetaSubdevice {
        vendor: 0x2,
        product_id: 0x1234,
        end_rx: 1,
        ..Default::default()
    });
    master.subdevice_inputs_mut(el1002_address).unwrap()[0] = 0b01;

    // The state machine thread takes the master over from here
    let mut eth_control = init_ethercat_with(master, "mock0", None);

    eth_control.change_state(EtherCATState::PreOp, STATE_CHANGE_TIMEOUT)?;
    println!(
        "found {:?} ethercat terminals: ",
        eth_control.get_subdevice_count()
    );

    eth_control.change_state(EtherCATState::Op, STATE_CHANGE_TIMEOUT)?;
    let subdevices = eth_control.try_get_subdevices_vec_sync()?;
    for sdev in &subdevices {
        println!(" - {:?}", sdev);
    }

    for report in eth_control.get_transition_reports() {
        println!(" - {report}");
    }

    let mut el1002 = EL1002::new();
    let mut last_mirrored = None;
    loop {
        if let Some(inputs) = eth_control.get_inputs() {
            for subdevice in &subdevices {
                if EL1002::identity().matches(subdevice) {
                    el1002.input(BitSlice::<u8, Lsb0>::from_slice(
                        &inputs[subdevice.start_tx..subdevice.end_tx],
                    ))?;
                }
            }
        }

        let mut mirrored = 0u8;
        for i in 0..el1002.get_port_count() {
            mirrored |= (el1002.get_input(i)? as u8) << i;
        }
        // Only print when the inputs change
        if last_mirrored != Some(mirrored) {
            last_mirrored = Some(mirrored);
            println!("EL1002 inputs {mirrored:#04b}");
        }

        // Mirror the inputs onto the output terminal
        if let Some(outputs) = eth_control.write_outputs() {
            for subdevice in &subdevices {
                if !EL1002::identity().matches(subdevice) {
                    outputs[subdevice.start_rx..subdevice.end_rx].fill(mirrored);
                }
            }
        }
        eth_control.send_outputs();
        std::thread::sleep(Duration::from_millis(50));
    }
}
