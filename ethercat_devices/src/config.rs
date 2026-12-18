/// A write to a CoE object dictionary entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdoWrite {
    pub index: u16,
    pub subindex: u8,
    data: [u8; 8],
    len: u8,
}

impl SdoWrite {

    /// Returns the data being written as a slice.
    pub fn data(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
}

/// Error encountered while preparing a device configuration.
#[derive(Debug)]
pub enum ConfigError {
    /// An individual configuration parameter is invalid.
    InvalidValue {
        parameter: &'static str,
        reason: String,
    },

    /// A combination of configuration parameters is invalid.
    InvalidCombination {
        reason: String,
    },
}

/// A high-level device configuration.
pub trait EthercatDeviceConfig: Default {
    /// Validates and translates the configuration into an ordered
    /// sequence of SDO writes.
    fn into_sdo_writes(self) -> Result<Vec<SdoWrite>, ConfigError>;
}

/// An EtherCAT device configurable through SDO writes.
pub trait ConfigurableEthercatDevice {
    type Config: EthercatDeviceConfig;

    /// Returns a device-specific configuration builder.
    fn config(&self) -> Self::Config {
        Self::Config::default()
    }
}

/// Builder for an ordered sequence of SDO writes.
///
/// Numeric values are encoded in little-endian byte order.
/// Writes are retained in insertion order.
#[derive(Default)]
pub struct ConfigBuilder {
    writes: Vec<SdoWrite>,
}

impl ConfigBuilder {
    fn write_bytes(
        &mut self,
        index: u16,
        subindex: u8,
        data: &[u8],
    ) -> &mut Self {
        let mut buf = [0; 8];
        buf[..data.len()].copy_from_slice(data);

        self.writes.push(SdoWrite {
            index,
            subindex,
            data: buf,
            len: data.len() as u8,
        });
        self
    }

    pub fn write_bool(
        &mut self,
        index: u16,
        subindex: u8,
        value: bool,
    ) -> &mut Self {
        self.write_u8(index, subindex, u8::from(value))
    }

    pub fn write_u8(
        &mut self,
        index: u16,
        subindex: u8,
        value: u8,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &[value])
    }

    pub fn write_u16(
        &mut self,
        index: u16,
        subindex: u8,
        value: u16,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &value.to_le_bytes())
    }

    pub fn write_u32(
        &mut self,
        index: u16,
        subindex: u8,
        value: u32,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &value.to_le_bytes())
    }

    pub fn write_i16(
        &mut self,
        index: u16,
        subindex: u8,
        value: i16,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &value.to_le_bytes())
    }

    pub fn write_i32(
        &mut self,
        index: u16,
        subindex: u8,
        value: i32,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &value.to_le_bytes())
    }

    pub fn write_f32(
        &mut self,
        index: u16,
        subindex: u8,
        value: f32,
    ) -> &mut Self {
        self.write_bytes(index, subindex, &value.to_le_bytes())
    }

    pub fn into_sdo_writes(self) -> Vec<SdoWrite> {
        self.writes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ExampleDevice;

    impl ConfigurableEthercatDevice for ExampleDevice {
        type Config = ExampleDeviceConfig;

        fn config(&self) -> Self::Config {
            ExampleDeviceConfig {
                enabled: false,
                sample_count: 1,
            }
        }
    }

    #[derive(Default)]
    struct ExampleDeviceConfig {
        enabled: bool,
        sample_count: u16,
    }

    impl ExampleDeviceConfig {
        fn enabled(mut self, value: bool) -> Self {
            self.enabled = value;
            self
        }

        fn sample_count(mut self, value: u16) -> Self {
            self.sample_count = value;
            self
        }
    }

    impl EthercatDeviceConfig for ExampleDeviceConfig {
        fn into_sdo_writes(self) -> Result<Vec<SdoWrite>, ConfigError> {
            if self.sample_count == 0 {
                return Err(ConfigError::InvalidValue {
                    parameter: "sample_count",
                    reason: "Must be greater than zero".into(),
                });
            }

            let mut config = ConfigBuilder::default();

            config
                .write_bool(0x8000, 0x01, self.enabled)
                .write_u16(0x8000, 0x02, self.sample_count);

            Ok(config.into_sdo_writes())
        }
    }

    #[test]
    fn test_sdo_write_u16() {
        let mut config = ConfigBuilder::default();
        config.write_u16(0x8000, 0x01, 1234);


        let writes = config.into_sdo_writes();
        let write = &writes[0];

        assert_eq!(write.index, 0x8000);
        assert_eq!(write.subindex, 0x01);
        assert_eq!(write.data(), &[0xD2, 0x04]);
    }

    #[test]
    fn test_device_config() {
        let device = ExampleDevice;

        let writes = device
            .config()
            .enabled(true)
            .sample_count(1234)
            .into_sdo_writes()
            .unwrap();

        assert_eq!(writes.len(), 2);

        assert_eq!(writes[0].index, 0x8000);
        assert_eq!(writes[0].subindex, 0x01);
        assert_eq!(writes[0].data(), &[0x01]);

        assert_eq!(writes[1].index, 0x8000);
        assert_eq!(writes[1].subindex, 0x02);
        assert_eq!(writes[1].data(), &[0xD2, 0x04]);
    }

    #[test]
    fn test_invalid_device_config() {
        let result = ExampleDevice
            .config()
            .sample_count(0)
            .into_sdo_writes();

        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue {
                parameter: "sample_count",
                ..
            })
        ));
    }

    #[test]
    fn test_config_write_order() {
        let device = ExampleDevice;

        let first = device
            .config()
            .enabled(true)
            .sample_count(1234)
            .into_sdo_writes()
            .unwrap();

        let second = device
            .config()
            .sample_count(1234)
            .enabled(true)
            .into_sdo_writes()
            .unwrap();

        assert_eq!(first, second);
    }
}
