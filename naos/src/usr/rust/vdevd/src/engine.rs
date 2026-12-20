//! Transport-independent vdevd state.

use crate::rng::{ChaCha20, RESEED_BYTES, SEED_BYTES};
use crate::rtc::{RtcState, RtcTime};

pub const EIO: i64 = -5;
pub const EINVAL: i64 = -22;
pub const ENOSPC: i64 = -28;
pub const ENOTSUP: i64 = -95;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceKind {
    Null = 1,
    Zero = 2,
    Full = 3,
}

impl DeviceKind {
    pub fn from_protocol(value: u32) -> Result<Self, i64> {
        match value {
            1 => Ok(Self::Null),
            2 => Ok(Self::Zero),
            3 => Ok(Self::Full),
            _ => Err(EINVAL),
        }
    }

    pub fn protocol(self) -> u32 {
        self as u32
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.strip_prefix("/dev/").unwrap_or(name);
        match name.trim_start_matches('/') {
            "null" => Some(Self::Null),
            "zero" => Some(Self::Zero),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RandomPolicy {
    /// Return EIO when no entropy source was available at startup.
    FailWithoutSeed,
    /// Block/report EAGAIN until a hardware reseed supplies entropy.
    BlockWithoutSeed,
}

pub struct VdevdCore {
    rng: Option<ChaCha20>,
    random_policy: RandomPolicy,
    bytes_generated: u64,
    rtc: RtcState,
    max_random_bytes: usize,
}

impl VdevdCore {
    pub fn new(
        seed: Option<[u8; SEED_BYTES]>,
        random_policy: RandomPolicy,
        rtc_time: RtcTime,
        alarm_supported: bool,
    ) -> Self {
        Self {
            rng: seed.map(ChaCha20::from_seed),
            random_policy,
            bytes_generated: 0,
            rtc: RtcState::new(rtc_time, alarm_supported),
            max_random_bytes: 65_536,
        }
    }

    pub fn entropy_available(&self) -> bool {
        self.rng.is_some()
    }

    pub fn reseed(&mut self, entropy: &[u8; SEED_BYTES]) -> Result<(), i64> {
        if let Some(rng) = self.rng.as_mut() {
            rng.reseed(entropy);
            self.bytes_generated = 0;
            Ok(())
        } else {
            self.rng = Some(ChaCha20::from_seed(*entropy));
            self.bytes_generated = 0;
            Ok(())
        }
    }

    pub fn bytes_since_reseed(&self) -> u64 {
        self.bytes_generated
    }

    pub fn needs_reseed(&self) -> bool {
        self.bytes_generated >= RESEED_BYTES
    }

    pub fn random_fill(&mut self, buffer: &mut [u8]) -> Result<u64, i64> {
        if buffer.len() > self.max_random_bytes {
            return Err(EINVAL);
        }
        let Some(rng) = self.rng.as_mut() else {
            return match self.random_policy {
                RandomPolicy::FailWithoutSeed => Err(EIO),
                RandomPolicy::BlockWithoutSeed => Err(-11),
            };
        };
        rng.fill(buffer);
        self.bytes_generated = self.bytes_generated.saturating_add(buffer.len() as u64);
        Ok(buffer.len() as u64)
    }

    pub fn pseudo_read(&self, kind: DeviceKind, buffer: &mut [u8]) -> Result<u64, i64> {
        match kind {
            DeviceKind::Null => Ok(0),
            DeviceKind::Zero | DeviceKind::Full => {
                buffer.fill(0);
                Ok(buffer.len() as u64)
            }
        }
    }

    pub fn pseudo_write(&self, kind: DeviceKind, bytes: &[u8]) -> Result<u64, i64> {
        match kind {
            DeviceKind::Null | DeviceKind::Zero => Ok(bytes.len() as u64),
            DeviceKind::Full => Err(ENOSPC),
        }
    }

    pub fn read_rtc(&self) -> Result<RtcTime, i64> {
        self.rtc.read_time()
    }

    pub fn set_rtc(&mut self, time: RtcTime, authorized: bool) -> Result<(), i64> {
        self.rtc.set_time(time, authorized)
    }

    pub fn get_alarm(&self) -> Result<(bool, RtcTime), i64> {
        self.rtc.get_alarm()
    }

    pub fn set_alarm(
        &mut self,
        enabled: bool,
        time: RtcTime,
        authorized: bool,
    ) -> Result<(), i64> {
        self.rtc.set_alarm(enabled, time, authorized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtc() -> RtcTime {
        RtcTime {
            year: 2026,
            month: 12,
            day: 18,
            hour: 12,
            minute: 0,
            second: 0,
            weekday: 5,
        }
    }

    #[test]
    fn pseudo_device_semantics_match_posix() {
        let core = VdevdCore::new(Some([1; 32]), RandomPolicy::FailWithoutSeed, rtc(), false);
        let mut buffer = [0xaa_u8; 16];
        assert_eq!(core.pseudo_read(DeviceKind::Null, &mut buffer), Ok(0));
        assert_eq!(buffer, [0xaa; 16]);
        assert_eq!(core.pseudo_write(DeviceKind::Null, &[1, 2, 3]), Ok(3));
        assert_eq!(core.pseudo_read(DeviceKind::Zero, &mut buffer), Ok(16));
        assert_eq!(buffer, [0; 16]);
        assert_eq!(core.pseudo_read(DeviceKind::Full, &mut buffer), Ok(16));
        assert_eq!(core.pseudo_write(DeviceKind::Full, &[1]), Err(ENOSPC));
        assert_eq!(DeviceKind::from_name("/dev/null"), Some(DeviceKind::Null));
        assert_eq!(DeviceKind::from_name("/dev/random"), None);
    }

    #[test]
    fn unseeded_random_never_returns_a_fixed_stream() {
        let mut core = VdevdCore::new(None, RandomPolicy::FailWithoutSeed, rtc(), false);
        let mut buffer = [0_u8; 32];
        assert_eq!(core.random_fill(&mut buffer), Err(EIO));
        assert_eq!(buffer, [0_u8; 32]);

        let mut blocking = VdevdCore::new(None, RandomPolicy::BlockWithoutSeed, rtc(), false);
        assert_eq!(blocking.random_fill(&mut buffer), Err(-11));
    }

    #[test]
    fn random_stream_advances_and_reseeds() {
        let mut core = VdevdCore::new(Some([4; 32]), RandomPolicy::FailWithoutSeed, rtc(), false);
        let mut first = [0_u8; 64];
        let mut second = [0_u8; 64];
        assert_eq!(core.random_fill(&mut first), Ok(64));
        assert_eq!(core.random_fill(&mut second), Ok(64));
        assert_ne!(first, second);
        assert_eq!(core.bytes_since_reseed(), 128);
        core.reseed(&[8; 32]).unwrap();
        let mut third = [0_u8; 64];
        core.random_fill(&mut third).unwrap();
        assert_ne!(second, third);
    }
}
