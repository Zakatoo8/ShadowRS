//! Unified monotonic QPC clock in 100-nanosecond ticks.
//!
//! All video frames (WGC / DXGI) and audio packets (`pu64QPCPosition` from WASAPI)
//! are converted into this single 100-ns timeline using overflow-safe `i128` arithmetic.

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Number of 100-nanosecond ticks in one second (matches Media Foundation / Windows FILETIME units).
pub const TICKS_PER_SECOND: i64 = 10_000_000;
/// Number of 100-nanosecond ticks in one millisecond.
pub const TICKS_PER_MILLISECOND: i64 = 10_000;
/// Number of 100-nanosecond ticks in one microsecond.
pub const TICKS_PER_MICROSECOND: i64 = 10;

/// Error returned when the Windows QPC timer cannot be queried or reports an invalid frequency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockError {
    QueryFrequencyFailed(String),
    InvalidFrequency(i64),
    QueryCounterFailed(String),
}

impl std::fmt::Display for ClockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueryFrequencyFailed(msg) => write!(f, "QueryPerformanceFrequency failed: {msg}"),
            Self::InvalidFrequency(freq) => {
                write!(f, "QueryPerformanceFrequency returned non-positive frequency: {freq}")
            }
            Self::QueryCounterFailed(msg) => write!(f, "QueryPerformanceCounter failed: {msg}"),
        }
    }
}

impl std::error::Error for ClockError {}

/// Converts a signed QPC counter value (or delta) into 100-ns ticks using `i128` intermediate math.
///
/// Returns `None` if `freq <= 0` or if the resulting 100-ns tick count overflows `i64`.
#[inline]
pub fn qpc_to_100ns(qpc: i64, freq: i64) -> Option<i64> {
    if freq <= 0 {
        return None;
    }
    let numerator = (qpc as i128).checked_mul(TICKS_PER_SECOND as i128)?;
    let ticks = numerator / (freq as i128);
    i64::try_from(ticks).ok()
}

/// Converts an unsigned QPC position (such as WASAPI `pu64QPCPosition`) into 100-ns ticks.
///
/// Returns `None` if `freq <= 0` or if the resulting 100-ns tick count overflows `i64`.
#[inline]
pub fn qpc_u64_to_100ns(qpc: u64, freq: i64) -> Option<i64> {
    if freq <= 0 {
        return None;
    }
    let numerator = (qpc as u128).checked_mul(TICKS_PER_SECOND as u128)?;
    let ticks = numerator / (freq as u128);
    i64::try_from(ticks).ok()
}

/// Converts the delta between two QPC samples (`end_qpc - start_qpc`) into 100-ns ticks.
#[inline]
pub fn qpc_delta_to_100ns(start_qpc: i64, end_qpc: i64, freq: i64) -> Option<i64> {
    if freq <= 0 {
        return None;
    }
    let delta = (end_qpc as i128) - (start_qpc as i128);
    let numerator = delta.checked_mul(TICKS_PER_SECOND as i128)?;
    let ticks = numerator / (freq as i128);
    i64::try_from(ticks).ok()
}

#[inline]
pub const fn ticks_100ns_to_us(ticks: i64) -> i64 {
    ticks / TICKS_PER_MICROSECOND
}

#[inline]
pub const fn ticks_100ns_to_ms(ticks: i64) -> i64 {
    ticks / TICKS_PER_MILLISECOND
}

#[inline]
pub const fn ms_to_ticks_100ns(ms: i64) -> Option<i64> {
    ms.checked_mul(TICKS_PER_MILLISECOND)
}

#[inline]
pub const fn secs_to_ticks_100ns(secs: u64) -> Option<i64> {
    if secs > i64::MAX as u64 {
        None
    } else {
        (secs as i64).checked_mul(TICKS_PER_SECOND)
    }
}

/// Process-wide monotonic QPC clock handle.
///
/// `QpcClock` caches the immutable hardware performance frequency at construction time
/// and records an origin counter value for relative timestamps.
#[derive(Debug, Clone, Copy)]
pub struct QpcClock {
    freq: i64,
    origin_qpc: i64,
}

impl QpcClock {
    /// Initializes a new QPC clock by querying the OS performance frequency and initial counter.
    pub fn new() -> Result<Self, ClockError> {
        let mut freq: i64 = 0;
        // SAFETY: `freq` is a valid mutable pointer to an `i64`.
        unsafe { QueryPerformanceFrequency(&mut freq) }
            .map_err(|e| ClockError::QueryFrequencyFailed(e.to_string()))?;
        if freq <= 0 {
            return Err(ClockError::InvalidFrequency(freq));
        }

        let mut origin_qpc: i64 = 0;
        // SAFETY: `origin_qpc` is a valid mutable pointer to an `i64`.
        unsafe { QueryPerformanceCounter(&mut origin_qpc) }
            .map_err(|e| ClockError::QueryCounterFailed(e.to_string()))?;

        Ok(Self { freq, origin_qpc })
    }

    #[inline]
    pub const fn frequency(&self) -> i64 {
        self.freq
    }

    #[inline]
    pub const fn origin_qpc(&self) -> i64 {
        self.origin_qpc
    }

    /// Reads the raw monotonic QPC counter value.
    #[inline]
    pub fn now_qpc(&self) -> i64 {
        let mut counter: i64 = 0;
        // On Windows XP and later, QueryPerformanceCounter always succeeds on valid pointers.
        // SAFETY: `counter` is a valid mutable pointer to an `i64`.
        let _ = unsafe { QueryPerformanceCounter(&mut counter) };
        counter
    }

    /// Returns the current absolute QPC timestamp converted to 100-ns ticks.
    #[inline]
    pub fn now_100ns(&self) -> i64 {
        qpc_to_100ns(self.now_qpc(), self.freq).unwrap_or(0)
    }

    /// Returns elapsed 100-ns ticks since this clock instance was created.
    #[inline]
    pub fn elapsed_100ns(&self) -> i64 {
        qpc_delta_to_100ns(self.origin_qpc, self.now_qpc(), self.freq).unwrap_or(0)
    }

    /// Converts a raw signed QPC timestamp (e.g. DXGI `LastPresentTime`) to 100-ns ticks.
    #[inline]
    pub fn convert_qpc_to_100ns(&self, qpc: i64) -> Option<i64> {
        qpc_to_100ns(qpc, self.freq)
    }

    /// Converts a raw unsigned QPC timestamp (e.g. WASAPI `pu64QPCPosition`) to 100-ns ticks.
    #[inline]
    pub fn convert_u64_qpc_to_100ns(&self, qpc: u64) -> Option<i64> {
        qpc_u64_to_100ns(qpc, self.freq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_monotonic() {
        let clock = QpcClock::new().expect("QPC clock should initialize on Windows");
        assert!(clock.frequency() > 0);

        let mut prev_qpc = clock.now_qpc();
        let mut prev_100ns = clock.now_100ns();
        let mut prev_elapsed = clock.elapsed_100ns();

        for _ in 0..10_000 {
            let cur_qpc = clock.now_qpc();
            let cur_100ns = clock.now_100ns();
            let cur_elapsed = clock.elapsed_100ns();

            assert!(cur_qpc >= prev_qpc, "raw QPC regressed: {cur_qpc} < {prev_qpc}");
            assert!(
                cur_100ns >= prev_100ns,
                "100ns QPC regressed: {cur_100ns} < {prev_100ns}"
            );
            assert!(
                cur_elapsed >= prev_elapsed,
                "elapsed 100ns regressed: {cur_elapsed} < {prev_elapsed}"
            );

            prev_qpc = cur_qpc;
            prev_100ns = cur_100ns;
            prev_elapsed = cur_elapsed;
        }
    }

    #[test]
    fn qpc_conversion_does_not_overflow_intermediate_i64() {
        // With naive i64 math, `qpc * 10_000_000` overflows i64 as soon as qpc > 9.22e11
        // (~25 hours at 10 MHz). i128 intermediate math handles decades of uptime cleanly.
        let freq_10mhz = 10_000_000_i64;
        let hundred_years_ticks = 100_i64 * 365 * 86_400 * freq_10mhz;
        assert_eq!(
            qpc_to_100ns(hundred_years_ticks, freq_10mhz),
            Some(hundred_years_ticks)
        );

        let freq_24mhz = 24_000_000_i64;
        let one_year_24mhz = 365_i64 * 86_400 * freq_24mhz;
        let expected_100ns = 365_i64 * 86_400 * TICKS_PER_SECOND;
        assert_eq!(qpc_to_100ns(one_year_24mhz, freq_24mhz), Some(expected_100ns));

        // High frequency (1 GHz): large raw counter still converts cleanly to i64 100-ns ticks.
        let freq_1ghz = 1_000_000_000_i64;
        let large_u64 = u64::MAX / 4;
        let converted = qpc_u64_to_100ns(large_u64, freq_1ghz);
        assert!(converted.is_some());
        assert_eq!(converted.unwrap(), (large_u64 / 100) as i64);
    }

    #[test]
    fn qpc_conversion_rejects_invalid_frequency_and_true_i64_overflow() {
        assert_eq!(qpc_to_100ns(1_000, 0), None);
        assert_eq!(qpc_to_100ns(1_000, -10_000_000), None);
        assert_eq!(qpc_u64_to_100ns(1_000, 0), None);
        assert_eq!(qpc_delta_to_100ns(10, 20, 0), None);

        // If freq is 1 Hz, i64::MAX seconds definitely cannot fit in i64 100-ns ticks.
        assert_eq!(qpc_to_100ns(i64::MAX, 1), None);
        assert_eq!(qpc_u64_to_100ns(u64::MAX, 10_000_000), None);
    }

    #[test]
    fn exact_unit_conversions() {
        assert_eq!(qpc_to_100ns(3_579_545, 3_579_545), Some(TICKS_PER_SECOND));
        assert_eq!(qpc_delta_to_100ns(1_000_000, 2_500_000, 1_000_000), Some(15_000_000));
        assert_eq!(ticks_100ns_to_us(15_000_000), 1_500_000);
        assert_eq!(ticks_100ns_to_ms(15_000_000), 1_500);
        assert_eq!(ms_to_ticks_100ns(1_500), Some(15_000_000));
        assert_eq!(secs_to_ticks_100ns(120), Some(1_200_000_000));
    }
}
