use crate::Error;

/// Size of the serialized audio header used by stream-info and mic setup.
pub const AUDIO_HEADER_SIZE: usize = 0x0e;

/// Audio stream parameters announced by the console in `StreamInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioHeader {
    pub channels: u8,
    pub bits: u8,
    pub rate: u32,
    pub frame_size: u32,
    pub unknown: u32,
}

impl AudioHeader {
    pub const fn new(channels: u8, bits: u8, rate: u32, frame_size: u32) -> Self {
        Self {
            channels,
            bits,
            rate,
            frame_size,
            unknown: 1,
        }
    }

    /// Parse the 14-byte on-wire representation.
    pub fn parse(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < AUDIO_HEADER_SIZE {
            return Err(Error::BufferTooSmall);
        }
        Ok(Self {
            channels: buf[0],
            bits: buf[1],
            rate: u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]),
            frame_size: u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]),
            unknown: u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]),
        })
    }

    /// Serialize to the 14-byte on-wire representation.
    pub fn serialize(&self) -> [u8; AUDIO_HEADER_SIZE] {
        let mut buf = [0u8; AUDIO_HEADER_SIZE];
        buf[0] = self.channels;
        buf[1] = self.bits;
        buf[2..6].copy_from_slice(&self.rate.to_be_bytes());
        buf[6..10].copy_from_slice(&self.frame_size.to_be_bytes());
        buf[10..14].copy_from_slice(&self.unknown.to_be_bytes());
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = AudioHeader::new(2, 16, 48000, 480);
        let raw = h.serialize();
        assert_eq!(raw[0], 2);
        assert_eq!(raw[1], 16);
        let parsed = AudioHeader::parse(&raw).unwrap();
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.bits, 16);
        assert_eq!(parsed.rate, 48000);
        assert_eq!(parsed.frame_size, 480);
        assert_eq!(parsed.unknown, 1);
    }
}
