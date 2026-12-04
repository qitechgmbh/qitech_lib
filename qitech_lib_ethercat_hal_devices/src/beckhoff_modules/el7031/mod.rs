use qitech_lib_ethercat_hal::{DeviceError, PdoError};
pub mod coe;
pub mod pdo;
use coe::EL7031Configuration;
use pdo::{EL7031RxPdo, EL7031TxPdo};
use qitech_lib_ethercat_hal::{
    device::Configuration,
    helpers::counter_wrapper_u16_i128::CounterWrapperU16U128,
    io::stepper_velocity_el70x1::{
        StepperVelocityEL70x1Device, StepperVelocityEL70x1Input, StepperVelocityEL70x1Output,
    },
    pdo::{RxPdo, TxPdo},
    shared_config::el70x1::EL70x1OperationMode,
};
use qitech_lib_ethercat_hal_derive::EthercatDevice;

use super::{
    EthercatDeviceIdentity, EthercatDeviceProcessing, IdentifiedDevice, NewEthercatDevice,
};

const ERROR_RESET_PERIOD_CYCLES: u8 = 50;

#[derive(Debug, Clone, EthercatDevice)]
pub struct EL7031 {
    pub txpdo: EL7031TxPdo,
    pub rxpdo: EL7031RxPdo,
    pub configuration: EL7031Configuration,
    pub counter_wrapper: CounterWrapperU16U128,
    bus_operational: bool,
    manual_reset: bool,
    error_reset_cycle: u8,
}

impl EthercatDeviceProcessing for EL7031 {
    fn input_post_process(&mut self) -> Result<(), DeviceError> {
        let enc_status_compact = match &self.txpdo.enc_status_compact {
            Some(value) => value,
            None => return Err(PdoError::MissingObject("enc_status_compact").into()),
        };

        // update the counter wrapper
        self.counter_wrapper.update(
            enc_status_compact.counter_value,
            enc_status_compact.counter_underflow,
            enc_status_compact.counter_overflow,
        );
        Ok(())
    }

    fn output_pre_process(&mut self) -> Result<(), DeviceError> {
        let enc_status_compact = match &self.txpdo.enc_status_compact {
            Some(value) => value,
            None => return Err(PdoError::MissingObject("enc_status_compact").into()),
        };

        let enc_control_compact = match &mut self.rxpdo.enc_control_compact {
            Some(value) => value,
            None => return Err(PdoError::MissingObject("enc_control_compact").into()),
        };

        let stm_status = match &self.txpdo.stm_status {
            Some(value) => value,
            None => return Err(PdoError::MissingObject("stm_status").into()),
        };

        let stm_control = match &mut self.rxpdo.stm_control {
            Some(value) => value,
            None => return Err(PdoError::MissingObject("stm_control").into()),
        };

        // Beckhoff 7010:02 triggers on rising edges; pulse 1 cycle every 50 cycles (~20 Hz)
        // on persistent errors while preserving explicit manual reset.
        let auto_reset = if stm_status.error {
            let pulse = self.error_reset_cycle == 0;
            self.error_reset_cycle = (self.error_reset_cycle + 1) % ERROR_RESET_PERIOD_CYCLES;
            pulse
        } else {
            self.error_reset_cycle = 0;
            false
        };
        stm_control.reset = self.manual_reset || auto_reset;

        // clear counter overflow/underflow flags by setting the counter to the current value
        if enc_status_compact.counter_overflow || enc_status_compact.counter_underflow {
            enc_control_compact.set_counter = true;
            enc_control_compact.set_counter_value = enc_status_compact.counter_value;
        }

        // set counter
        match self.counter_wrapper.pop_override() {
            Some(new_counter) => {
                enc_control_compact.set_counter = true;
                enc_control_compact.set_counter_value = new_counter;
            }
            None => {
                enc_control_compact.set_counter = false;
                enc_control_compact.set_counter_value = 0;
            }
        }

        Ok(())
    }

    fn set_bus_operational(&mut self, operational: bool) {
        self.bus_operational = operational;
    }

    fn is_bus_operational(&self) -> bool {
        self.bus_operational
    }
}

impl NewEthercatDevice for EL7031 {
    fn new() -> Self {
        let configuration: EL7031Configuration = EL7031Configuration::default();
        Self {
            txpdo: configuration.txpdo_assignment(),
            rxpdo: configuration.rxpdo_assignment(),
            configuration,
            counter_wrapper: CounterWrapperU16U128::new(),
            bus_operational: true,
            manual_reset: false,
            error_reset_cycle: 0,
        }
    }
}

impl StepperVelocityEL70x1Device for EL7031 {
    fn set_output(
        &mut self,
        port: usize,
        value: StepperVelocityEL70x1Output,
    ) -> Result<(), DeviceError> {
        // check if operating mode is velocity
        if self.configuration.stm_features.operation_mode != EL70x1OperationMode::DirectVelocity {
            panic!(
                "Operation mode is not velocity, but {:?}",
                self.configuration.stm_features.operation_mode
            );
        }

        match port {
            0 => {
                // set the counter override if provided
                if let Some(new_counter) = value.set_counter {
                    self.counter_wrapper.push_override(new_counter);
                }

                match &mut self.rxpdo.stm_control {
                    Some(stm_control) => {
                        self.manual_reset = value.reset;
                        stm_control.enable = value.enable;
                        stm_control.reduce_torque = value.reduce_torque;
                        stm_control.reset = value.reset;
                    }
                    None => {
                        return Err(PdoError::MissingObject("stm_control").into());
                    }
                }
                match &mut self.rxpdo.stm_velocity {
                    Some(stm_velocity) => {
                        stm_velocity.velocity = value.velocity;
                    }
                    None => {
                        return Err(PdoError::MissingObject("stm_velocity").into());
                    }
                }
                Ok(())
            }
            _ => {
                return Err(DeviceError::InvalidPort {
                    device: "EL7031",
                    port,
                });
            }
        }
    }

    fn get_input(&self, port: usize) -> Result<StepperVelocityEL70x1Input, DeviceError> {
        // check if operating mode is velocity
        if self.configuration.stm_features.operation_mode != EL70x1OperationMode::DirectVelocity {
            return Err(DeviceError::InvalidState {
                device: "EL7031",
                reason: "operation mode is not velocity",
            });
        }

        match port {
            0 => {
                let stm_status = match &self.txpdo.stm_status {
                    Some(value) => value,
                    None => return Err(PdoError::MissingObject("stm_status").into()),
                };

                Ok(StepperVelocityEL70x1Input {
                    counter_value: self.counter_wrapper.current(),
                    ready_to_enable: stm_status.ready_to_enable,
                    ready: stm_status.ready,
                    warning: stm_status.warning,
                    error: stm_status.error,
                    moving_positive: stm_status.moving_positive,
                    moving_negative: stm_status.moving_negative,
                    torque_reduced: stm_status.torque_reduced,
                })
            }
            _ => {
                return Err(DeviceError::InvalidPort {
                    device: "EL7031",
                    port,
                });
            }
        }
    }

    fn get_speed_range(
        &self,
        _port: usize,
    ) -> qitech_lib_ethercat_hal::shared_config::el70x1::EL70x1SpeedRange {
        self.configuration.stm_features.speed_range
    }

    fn get_output(&self, port: usize) -> Result<StepperVelocityEL70x1Output, DeviceError> {
        // check if operating mode is velocity
        if self.configuration.stm_features.operation_mode != EL70x1OperationMode::DirectVelocity {
            return Err(DeviceError::InvalidState {
                device: "EL7031",
                reason: "operation mode is not velocity",
            });
        }

        match port {
            0 => {
                let stm_control = match &self.rxpdo.stm_control {
                    Some(value) => value,
                    None => return Err(PdoError::MissingObject("stm_control").into()),
                };

                let stm_velocity = match &self.rxpdo.stm_velocity {
                    Some(value) => value,
                    None => return Err(PdoError::MissingObject("stm_velocity").into()),
                };

                Ok(StepperVelocityEL70x1Output {
                    velocity: stm_velocity.velocity,
                    enable: stm_control.enable,
                    reduce_torque: stm_control.reduce_torque,
                    reset: self.manual_reset,
                    set_counter: self.counter_wrapper.get_override(),
                })
            }
            _ => {
                return Err(DeviceError::InvalidPort {
                    device: "EL7031",
                    port,
                });
            }
        }
    }

    fn get_port_count(&self) -> usize {
        1
    }

    fn get_digital_input(&self, port: usize) -> Result<bool, DeviceError> {
        let error1 = DeviceError::InvalidPort {
            device: "EL7031",
            port,
        };

        Ok(match port {
            0 => {
                self.txpdo
                    .stm_status
                    .as_ref()
                    .ok_or(error1)?
                    .digital_input_1
            }
            1 => {
                self.txpdo
                    .stm_status
                    .as_ref()
                    .ok_or(error1)?
                    .digital_input_2
            }
            _ => {
                return Err(DeviceError::InvalidPort {
                    device: "EL7031",
                    port,
                });
            }
        })
    }

    fn get_digital_in_port_count(&self) -> usize {
        2
    }

    fn get_analog_input(
        &self,
        _port: usize,
    ) -> Result<qitech_lib_ethercat_hal::io::analog_input::AnalogInputInput, DeviceError> {
        Err(DeviceError::Unsupported {
            device: "EL7031",
            feature: "analog inputs",
        })
    }

    fn get_analog_port_count(&self) -> usize {
        0
    }

    fn analog_input_range(
        &self,
    ) -> Option<qitech_lib_ethercat_hal::io::analog_input::physical::AnalogInputRange> {
        None
    }

    fn is_enabled(&self, port: usize) -> bool {
        match self.get_output(port) {
            Ok(output) => output.enable,
            Err(_) => false,
        }
    }

    fn get_position(&self, port: usize) -> i128 {
        let input = self.get_input(port).unwrap();
        input.counter_value
    }

    fn set_position(&mut self, port: usize, position: i128) {
        let mut output = self.get_output(port).unwrap();
        output.set_counter = Some(position);
        self.set_output(port, output).unwrap();
    }

    fn set_enabled(&mut self, port: usize, enabled: bool) {
        let output = self.get_output(port);
        let mut output = match output {
            Ok(output) => output,
            Err(_) => return,
        };
        output.enable = enabled;
        let _ = self.set_output(port, output);
    }

    fn set_speed(&mut self, port: usize, steps_per_second: f64) -> Result<(), DeviceError> {
        // Get current state to preserve other output values
        let mut output = self.get_output(port).unwrap();

        // Get speed range from device to convert steps to velocity
        let speed_range = self.get_speed_range(port);
        let converter =
            qitech_lib_ethercat_hal::helpers::el70xx_velocity_converter::EL70x1VelocityConverter::new(&speed_range);
        let velocity = converter.steps_to_velocity(steps_per_second, true);

        output.velocity = velocity;

        // Write to device
        self.set_output(port, output)
    }

    fn get_speed(&self, port: usize) -> i32 {
        let output = self.get_output(port).unwrap();
        let speed_range = self.get_speed_range(port);
        let converter =
            qitech_lib_ethercat_hal::helpers::el70xx_velocity_converter::EL70x1VelocityConverter::new(&speed_range);
        converter.velocity_to_steps(output.velocity, true) as i32
    }
}

#[derive(Debug, Clone, Copy)]
pub enum EL7031StepperPort {
    STM1,
}

#[derive(Debug, Clone, Copy)]
pub enum EL7031DigitalInputPort {
    DI1,
    DI2,
}

impl IdentifiedDevice for EL7031 {
    fn identity() -> EthercatDeviceIdentity {
        EthercatDeviceIdentity {
            vendor: 0x2,
            product: 0x1b773052,
            revisions: &[0x1A0000, 0x190000],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitvec::prelude::*;
    use qitech_lib_ethercat_hal::device::EthercatDevice;

    fn make_velocity_device() -> EL7031 {
        let mut dev = EL7031::new();
        dev.configuration.stm_features.operation_mode = EL70x1OperationMode::DirectVelocity;
        dev.set_output(
            0,
            StepperVelocityEL70x1Output {
                velocity: 1234,
                enable: true,
                reduce_torque: false,
                reset: false,
                set_counter: None,
            },
        )
        .unwrap();
        dev
    }

    #[test]
    fn output_pre_process_single_cycle_error_rearms_reset_bit() {
        let mut dev = make_velocity_device();
        let mut buf = [0u8; 8];

        dev.txpdo.stm_status.as_mut().unwrap().error = false;
        dev.output_pre_process().unwrap();
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x01);

        dev.txpdo.stm_status.as_mut().unwrap().error = true;
        dev.output_pre_process().unwrap();
        buf.fill(0);
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x03);

        dev.txpdo.stm_status.as_mut().unwrap().error = false;
        dev.output_pre_process().unwrap();
        buf.fill(0);
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x01);
        assert_eq!(dev.rxpdo.stm_velocity.as_ref().unwrap().velocity, 1234);
    }

    #[test]
    fn output_pre_process_persistent_error_pulses_rising_edge() {
        let mut dev = make_velocity_device();
        let mut buf = [0u8; 8];
        dev.txpdo.stm_status.as_mut().unwrap().error = true;

        // Cycle 0 emits immediate rising edge, cycles 1..50 stay low, cycle 50 pulses again (~20 Hz).
        for cycle in 0..=ERROR_RESET_PERIOD_CYCLES {
            dev.output_pre_process().unwrap();
            buf.fill(0);
            dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
            let expected = if cycle == 0 || cycle == ERROR_RESET_PERIOD_CYCLES {
                0x03u8
            } else {
                0x01u8
            };
            assert_eq!(
                buf[4] & 0x03,
                expected,
                "unexpected reset bit at cycle {cycle}"
            );
        }

        // Clearing error resets cycle counter so the next error starts high immediately.
        dev.txpdo.stm_status.as_mut().unwrap().error = false;
        dev.output_pre_process().unwrap();
        buf.fill(0);
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x01);

        dev.txpdo.stm_status.as_mut().unwrap().error = true;
        dev.output_pre_process().unwrap();
        buf.fill(0);
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x03);
    }

    #[test]
    fn output_pre_process_preserves_manual_reset() {
        let mut dev = make_velocity_device();
        let mut buf = [0u8; 8];

        dev.set_output(
            0,
            StepperVelocityEL70x1Output {
                velocity: 1234,
                enable: true,
                reduce_torque: false,
                reset: true,
                set_counter: None,
            },
        )
        .unwrap();

        dev.txpdo.stm_status.as_mut().unwrap().error = false;
        dev.output_pre_process().unwrap();
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x03);

        dev.set_output(
            0,
            StepperVelocityEL70x1Output {
                velocity: 1234,
                enable: true,
                reduce_torque: false,
                reset: false,
                set_counter: None,
            },
        )
        .unwrap();
        dev.output_pre_process().unwrap();
        buf.fill(0);
        dev.output(buf.view_bits_mut::<Lsb0>()).unwrap();
        assert_eq!(buf[4] & 0x03, 0x01);
    }
}
