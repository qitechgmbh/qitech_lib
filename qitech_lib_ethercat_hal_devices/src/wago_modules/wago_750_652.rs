use crate::{DynamicEthercatDevice, EthercatDevice, EthercatDynamicPDO};
use crate::{EthercatDeviceIdentity, IdentifiedDevice};
use crate::{EthercatDeviceProcessing, NewEthercatDevice};
use bitvec::field::BitField;
use qitech_lib_ethercat_hal::DeviceError;
use qitech_lib_ethercat_hal::PdoError;
use qitech_lib_ethercat_hal::io::serial_interface::SerialInterfaceDevice;
const WAGO750_652_MAX_BUF_LENGTH: usize = 48;

#[derive(Clone)]
pub struct Wago750_652 {
    tx_bit_offset: usize,
    rx_bit_offset: usize,
    started_init: bool,
    init_complete: bool,
    pub rx_pdo: Wago750_652RxPdo,
    pub tx_pdo: Wago750_652TxPdo,
    has_messages_last_toggle: bool,
}

#[derive(Clone, Default, Debug)]
pub struct Wago750_652Control {
    pub transmit_request: bool, // Transmit request
    pub receive_ack: bool,      // Receive acknowledge
    pub init_request: bool,     // Initialization request
    pub send_continuous: bool,  // Send continuous
    pub output_length: usize,
}

#[derive(Clone, Debug)]
pub struct Wago750_652RxPdo {
    pub control: Wago750_652Control,
    pub out_buffer: [u8; WAGO750_652_MAX_BUF_LENGTH],
}

impl Default for Wago750_652RxPdo {
    fn default() -> Self {
        Self {
            control: Default::default(),
            out_buffer: [0u8; WAGO750_652_MAX_BUF_LENGTH],
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct Wago750_652Status {
    pub transmit_ack: bool, //
    pub receive_request: bool,
    pub init_ack: bool,
    pub buf_full: bool,
    pub buf_empty: bool, // Buffer is empty (Sending inactive)
    pub error_parity: bool,
    pub error_framing: bool, // Frame is corrupt?
    pub error_overrun: bool, // Byte/s was lost on receive
    pub input_length: usize,
}

#[derive(Clone, Debug)]
pub struct Wago750_652TxPdo {
    pub status: Wago750_652Status,
    pub in_buffer: [u8; WAGO750_652_MAX_BUF_LENGTH],
}

impl Default for Wago750_652TxPdo {
    fn default() -> Self {
        Self {
            status: Default::default(),
            in_buffer: [0u8; WAGO750_652_MAX_BUF_LENGTH],
        }
    }
}

impl DynamicEthercatDevice for Wago750_652 {}
impl EthercatDynamicPDO for Wago750_652 {
    fn get_tx_offset(&self) -> usize {
        self.tx_bit_offset
    }

    fn get_rx_offset(&self) -> usize {
        self.rx_bit_offset
    }

    fn set_tx_offset(&mut self, offset: usize) {
        self.tx_bit_offset = offset
    }

    fn set_rx_offset(&mut self, offset: usize) {
        self.rx_bit_offset = offset
    }
}

impl EthercatDevice for Wago750_652 {
    fn into_any_boxed(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
    fn input(
        &mut self,
        input: &bitvec::prelude::BitSlice<u8, bitvec::prelude::Lsb0>,
    ) -> Result<(), PdoError> {
        self.tx_pdo.in_buffer.fill(0u8);

        self.tx_pdo.status.transmit_ack = *input.get(0).expect("Missing buf_empty bit");
        self.tx_pdo.status.receive_request = *input.get(1).expect("Missing buf_empty bit");
        self.tx_pdo.status.init_ack = *input.get(2).expect("Missing buf_empty bit");
        self.tx_pdo.status.buf_full = *input.get(6).expect("Missing buf_empty bit");
        self.tx_pdo.status.buf_empty = *input.get(11).expect("Missing buf_empty bit");
        self.tx_pdo.status.error_parity = *input.get(13).expect("Missing buf_empty bit");
        self.tx_pdo.status.error_framing = *input.get(14).expect("Missing buf_empty bit");
        self.tx_pdo.status.error_overrun = *input.get(15).expect("Missing buf_empty bit");
        // Im sorry but this is what you get by splitting the len across different bytes ...
        self.tx_pdo.status.input_length = ((*input.get(3).expect("Missing buf_empty bit") as u8)
            ^ ((*input.get(4).expect("Missing buf_empty bit") as u8) << 1)
            ^ ((*input.get(5).expect("Missing buf_empty bit") as u8) << 2)
            ^ ((*input.get(8).expect("Missing buf_empty bit") as u8) << 3)
            ^ ((*input.get(9).expect("Missing buf_empty bit") as u8) << 4)
            ^ ((*input.get(10).expect("Missing buf_empty bit") as u8) << 5))
            as usize;

        // the serial bytes start at bit 16,
        // then we calculate the offset of when the serial bytes buffer is over, which for the 24byte pdo is 22bytes
        // to get the size in bits we do 22 * 8 -> 176bits
        let serial_bytes = input[16..(16 + 22 * 8_usize)].chunks_exact(8);
        for (i, val) in serial_bytes.enumerate() {
            self.tx_pdo.in_buffer[i] = val.load_le();
        }
        Ok(())
    }

    fn input_len(&self) -> usize {
        24
    }

    fn output(
        &self,
        output: &mut bitvec::prelude::BitSlice<u8, bitvec::prelude::Lsb0>,
    ) -> Result<(), PdoError> {
        let mut ol0_i = 5; // Ol0 starts at bit 5 and goes to bit 7 (inclusive) 
        let mut ol1_i = 8;

        output.set(0, self.rx_pdo.control.transmit_request);
        output.set(1, self.rx_pdo.control.receive_ack);
        output.set(2, self.rx_pdo.control.init_request);
        output.set(3, self.rx_pdo.control.send_continuous);

        for i in 0..3 {
            // Rust type system proceeds to annoy once again, we need to add a != at the end, because a cast to bool is just too dangeerous obviously
            output.set(ol0_i, ((self.rx_pdo.control.output_length >> i) & 1) != 0);
            ol0_i += 1;
        }

        for i in 3..6 {
            output.set(ol1_i, ((self.rx_pdo.control.output_length >> i) & 1) != 0);
            ol1_i += 1;
        }
        let data_start = 16;
        for (i, &byte) in self.rx_pdo.out_buffer.iter().take(22).enumerate() {
            output[(data_start + i * 8)..(data_start + (i + 1) * 8)].store_le(byte);
        }
        Ok(())
    }

    fn output_len(&self) -> usize {
        24
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn is_module(&self) -> bool {
        true
    }

    fn input_checked(
        &mut self,
        input: &bitvec::prelude::BitSlice<u8, bitvec::prelude::Lsb0>,
    ) -> Result<(), PdoError> {
        self.input(input)
    }

    fn output_checked(
        &self,
        output: &mut bitvec::prelude::BitSlice<u8, bitvec::prelude::Lsb0>,
    ) -> Result<(), PdoError> {
        self.output(output)?;
        Ok(())
    }
}

impl EthercatDeviceProcessing for Wago750_652 {}

impl NewEthercatDevice for Wago750_652 {
    fn new() -> Self {
        Self {
            tx_bit_offset: 0,
            rx_bit_offset: 0,
            rx_pdo: Wago750_652RxPdo::default(),
            tx_pdo: Wago750_652TxPdo::default(),
            started_init: false,
            init_complete: false,
            has_messages_last_toggle: false,
        }
    }
}

impl std::fmt::Debug for Wago750_652 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Wago750_652")
    }
}

#[derive(Clone)]
pub enum Wago750_652Port {
    SI1, // Serial
}

impl SerialInterfaceDevice for Wago750_652 {
    fn serial_interface_read_message(&mut self, port: usize) -> Option<Vec<u8>> {
        if !self.serial_interface_has_messages(port) {
            return None;
        } else {
            let in_len = self.tx_pdo.status.input_length;
            let received_data = self.tx_pdo.in_buffer[0..in_len].to_vec();

            if received_data.is_empty() {
                return None;
            }

            self.has_messages_last_toggle = self.tx_pdo.status.receive_request;
            self.rx_pdo.control.receive_ack = !self.rx_pdo.control.receive_ack;

            Some(received_data)
        }
    }

    fn serial_interface_write_message(
        &mut self,
        _port: usize,
        message: Vec<u8>,
    ) -> Result<bool, DeviceError> {
        if message.len() > WAGO750_652_MAX_BUF_LENGTH {
            return Err(PdoError::MessageTooLong {
                len: message.len(),
                max: 22,
            }
            .into());
        }

        if message.is_empty() {
            return Ok(self.rx_pdo.control.transmit_request == self.tx_pdo.status.transmit_ack);
        }

        let bytes = message.as_slice();
        self.rx_pdo.control.output_length = message.len();
        self.rx_pdo.out_buffer.fill(0u8);
        self.rx_pdo.out_buffer[0..message.len()].copy_from_slice(&bytes[0..message.len()]);
        self.rx_pdo.control.transmit_request = !self.rx_pdo.control.transmit_request;
        Ok(true)
    }

    fn serial_interface_has_messages(&mut self, _port: usize) -> bool {
        if !self.init_complete {
            return false;
        }
        return self.tx_pdo.status.receive_request != self.has_messages_last_toggle;
    }

    fn get_serial_encoding(
        &self,
        _port: usize,
    ) -> Option<qitech_lib_ethercat_hal::io::serial_interface::SerialEncoding> {
        None
    }

    fn get_baudrate(&self, _port: usize) -> Option<u32> {
        // Right now we cant change it on the fly because WAGO ONLY supports setting via
        // Codesys OR WAGO I/O Check the way it is set with Codesys is also NOT documented ...
        // My Hunch is that the 0x2010 0x2011 register can be used to configure that with COE its not documented though
        None
    }

    /*
        Needs to be called multiple times until it returns true, at which point it is ready to be used
    */
    fn serial_interface_initialize(&mut self, _port: usize) -> bool {
        if !self.rx_pdo.control.init_request && !self.tx_pdo.status.init_ack && !self.started_init {
            self.rx_pdo.control.init_request = true;
            self.rx_pdo.control.output_length = 0;
            self.started_init = true;
            return false;
        }

        if self.rx_pdo.control.init_request && self.tx_pdo.status.init_ack {
            self.rx_pdo.control.init_request = false;
            self.rx_pdo.control.output_length = 0;
            return false;
        }

        if !self.rx_pdo.control.init_request && self.tx_pdo.status.init_ack {
            return false;
        }

        if !self.rx_pdo.control.init_request && !self.tx_pdo.status.init_ack && self.started_init {
            if !self.init_complete {
                self.rx_pdo.control.transmit_request = self.tx_pdo.status.transmit_ack;
                self.rx_pdo.control.receive_ack = self.tx_pdo.status.receive_request;
                self.has_messages_last_toggle = self.tx_pdo.status.receive_request;
                self.init_complete = true;
            }
            return true;
        }
        false
    }

    fn serial_interface_reset_init(&mut self, _port: usize) {
        self.started_init = false;
        self.init_complete = false;
        self.rx_pdo.control.init_request = false;
        self.rx_pdo.control.output_length = 0;
    }
}

impl IdentifiedDevice for Wago750_652 {
    fn identity() -> EthercatDeviceIdentity {
        EthercatDeviceIdentity {
            // Modules have no vendor id of their own, it is the vendor of the 750-354 coupler
            vendor: 0x00000021,
            product: 106043250,
            revisions: &[0],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitvec::prelude::*;

    const TA: u8 = 1 << 0;
    const RR: u8 = 1 << 1;
    const INIT_ACK: u8 = 1 << 2;
    const TR: u8 = 1 << 0;
    const RA: u8 = 1 << 1;
    const INIT_REQ: u8 = 1 << 2;

    fn feed_tx_pdo(dev: &mut Wago750_652, status_flags: u8, data: &[u8]) {
        let mut raw = [0u8; 24];
        let len = data.len() as u8;
        raw[0] = (status_flags & 0b111) | ((len & 0b111) << 3);
        raw[1] = (len >> 3) & 0b111;
        raw[2..2 + data.len()].copy_from_slice(data);
        dev.input(raw.view_bits::<Lsb0>())
            .expect("Wago750_652 input");
    }

    fn read_rx_pdo(dev: &Wago750_652) -> [u8; 24] {
        let mut raw = [0u8; 24];
        dev.output(raw.view_bits_mut::<Lsb0>())
            .expect("Wago750_652 output");
        raw
    }

    fn complete_handshake(dev: &mut Wago750_652, status_flags: u8, data: &[u8]) {
        feed_tx_pdo(dev, status_flags, data);
        assert!(!dev.serial_interface_initialize(0));
        assert_eq!(read_rx_pdo(dev)[0] & INIT_REQ, INIT_REQ);
        feed_tx_pdo(dev, status_flags | INIT_ACK, data);
        assert!(!dev.serial_interface_initialize(0));
        assert_eq!(read_rx_pdo(dev)[0] & INIT_REQ, 0);
        feed_tx_pdo(dev, status_flags, data);
        assert!(dev.serial_interface_initialize(0));
    }

    #[test]
    fn reset_init_gates_unread_rx_and_aligns_toggles_on_raw_pdos() {
        let mut dev = Wago750_652::new();
        complete_handshake(&mut dev, 0, &[]);

        // Leave an unread RX frame pending before reset.
        feed_tx_pdo(&mut dev, TA | RR, &[9, 8, 7]);
        assert!(dev.serial_interface_has_messages(0));

        dev.serial_interface_reset_init(0);
        assert!(!dev.serial_interface_has_messages(0));
        assert_eq!(dev.serial_interface_read_message(0), None);

        // Complete re-init with asymmetric terminal toggles (TA=1, RR=0).
        complete_handshake(&mut dev, TA, &[]);
        assert_eq!(read_rx_pdo(&dev)[0] & (TR | RA), TR);
        assert!(!dev.serial_interface_has_messages(0));
        assert!(dev.serial_interface_write_message(0, Vec::new()).unwrap());

        // In-flight TX toggle is not clobbered by a repeated initialize() call.
        assert!(dev.serial_interface_write_message(0, vec![0x55]).unwrap());
        assert_eq!(read_rx_pdo(&dev)[0] & TR, 0);
        assert!(dev.serial_interface_initialize(0));
        assert_eq!(read_rx_pdo(&dev)[0] & TR, 0);
        assert!(!dev.serial_interface_write_message(0, Vec::new()).unwrap());
    }
}
