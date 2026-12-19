/// Beckhoff EL2002: 2-channel digital output terminal.
///
/// 24 V DC, max. 0.5 A per channel, short-circuit protected.
///
/// # Outputs
///
/// Accessible through [`OutputAccess::outputs`].
///
/// | Index | Channel | Type |
/// |-------|---------|------|
/// | 0     | DO 1    | bool |
/// | 1     | DO 2    | bool |
///
/// `false` represents an inactive output.
/// `true` represents an active output.
pub type EL2002 = private::EL200X<2>;

/// Beckhoff EL2004: 4-channel digital output terminal.
///
/// 24 V DC, max. 0.5 A per channel, short-circuit protected.
///
/// # Outputs
///
/// Accessible through [`OutputAccess::outputs`].
///
/// | Index | Channel | Type |
/// |-------|---------|------|
/// | 0     | DO 1    | bool |
/// | 1     | DO 2    | bool |
/// | 2     | DO 3    | bool |
/// | 3     | DO 4    | bool |
///
/// `false` represents an inactive output.
/// `true` represents an active output.
pub type EL2004 = private::EL200X<4>;

/// Beckhoff EL2008: 8-channel digital output terminal.
///
/// 24 V DC, max. 0.5 A per channel, short-circuit protected.
///
/// # Outputs
///
/// Accessible through [`OutputAccess::outputs`].
///
/// | Index | Channel | Type |
/// |-------|---------|------|
/// | 0     | DO 1    | bool |
/// | 1     | DO 2    | bool |
/// | 2     | DO 3    | bool |
/// | 3     | DO 4    | bool |
/// | 4     | DO 5    | bool |
/// | 5     | DO 6    | bool |
/// | 6     | DO 7    | bool |
/// | 7     | DO 8    | bool |
///
/// `false` represents an inactive output.
/// `true` represents an active output.
pub type EL2008 = private::EL200X<8>;

// We hide the generic type itself, so that nobody writes el200x::EL200X::<16>::new() by accident.
mod private {
    use crate::{EthercatDevice, OutputAccess};

    pub struct EL200X<const N: usize> {
        values: [bool; N],
    }

    impl<const N: usize> EL200X<N> {
        pub const fn new() -> Self {
            Self { values: [false; N] }
        }

        fn assign_bits(&self, bits: &mut crate::PdoBits) {
            for (index, value) in self.values.iter().enumerate() {
                bits.set(index, *value);
            }
        }
    }

    impl<const N: usize> OutputAccess for EL200X<N> {
        type Outputs = [bool; N];

        fn outputs_mut(&mut self) -> &mut Self::Outputs {
            &mut self.values
        }
    }

    impl<const N: usize> EthercatDevice for EL200X<N> {
        fn pre_rx(&mut self, _ctx: &crate::CycleContext, pdo: &mut crate::PdoBits) {
            self.assign_bits(pdo);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use bitvec::prelude::*;

        #[test]
        fn el2002_assign_values() {
            let mut device = EL200X::<2>::new();
            let mut data = 0u8;

            device.outputs_mut().copy_from_slice(&[true, false]);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..2]);
            assert_eq!(data, 0b0000_0001);

            device.outputs_mut().copy_from_slice(&[false, true]);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..2]);
            assert_eq!(data, 0b0000_0010);
        }

        #[test]
        fn el2002_assign_values_reset() {
            let mut device = EL200X::<2>::new();
            let mut data = 0u8;

            device.outputs_mut().fill(true);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..2]);
            assert_eq!(data, 0b0000_0011);

            device.outputs_mut().fill(false);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..2]);
            assert_eq!(data, 0b0000_0000);
        }

        #[test]
        fn el2004_assign_values() {
            let mut device = EL200X::<4>::new();
            let mut data = 0u8;

            device
                .outputs_mut()
                .copy_from_slice(&[true, false, true, false]);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..4]);
            assert_eq!(data, 0b0000_0101);

            device
                .outputs_mut()
                .copy_from_slice(&[false, true, false, true]);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..4]);
            assert_eq!(data, 0b0000_1010);
        }

        #[test]
        fn el2004_assign_values_reset() {
            let mut device = EL200X::<4>::new();
            let mut data = 0u8;

            device.outputs_mut().fill(true);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..4]);
            assert_eq!(data, 0b0000_1111);

            device.outputs_mut().fill(false);
            device.assign_bits(&mut data.view_bits_mut::<Lsb0>()[..4]);
            assert_eq!(data, 0b0000_0000);
        }

        #[test]
        fn el2008_assign_values() {
            let mut device = EL200X::<8>::new();
            let mut data = 0u8;

            device
                .outputs_mut()
                .copy_from_slice(&[true, false, true, true, false, false, true, false]);
            device.assign_bits(data.view_bits_mut::<Lsb0>());
            assert_eq!(data, 0b0100_1101);

            device
                .outputs_mut()
                .copy_from_slice(&[false, true, false, false, true, true, false, true]);
            device.assign_bits(data.view_bits_mut::<Lsb0>());
            assert_eq!(data, 0b1011_0010);
        }

        #[test]
        fn el2008_assign_values_reset() {
            let mut device = EL200X::<8>::new();
            let mut data = 0u8;

            device.outputs_mut().fill(true);
            device.assign_bits(data.view_bits_mut::<Lsb0>());
            assert_eq!(data, 0b1111_1111);

            device.outputs_mut().fill(false);
            device.assign_bits(data.view_bits_mut::<Lsb0>());
            assert_eq!(data, 0b0000_0000);
        }
    }
}
