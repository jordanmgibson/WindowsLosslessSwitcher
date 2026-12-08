//! Pure decisions for live source-rate matching. No device writes occur here.
use serde::{Deserialize, Serialize};

pub const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
pub const OUTPUT_RATES: [u32; 14] = [
    8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000, 176400,
    192000,
];

/// Exact source rate first, then descending integer divisors. Never upsample
/// or jump between the 44.1 and 48 kHz families to approximate a match.
pub fn integer_rate_candidates(source_hz: u32) -> Vec<u32> {
    if !RATES.contains(&source_hz) {
        return Vec::new();
    }
    OUTPUT_RATES
        .into_iter()
        .rev()
        .filter(|rate| source_hz.is_multiple_of(*rate))
        .collect()
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RateChoice {
    pub source_hz: u32,
    pub output_hz: u32,
    pub divisor: u32,
}

/// The adapter returns false only for a rejected rate with no write or a
/// verified rollback. Other errors abort negotiation; they are not "unsupported".
pub fn negotiate_integer_rate<E>(
    source_hz: u32,
    mut attempt: impl FnMut(u32) -> Result<bool, E>,
) -> Result<Option<RateChoice>, E> {
    for rate in integer_rate_candidates(source_hz) {
        if attempt(rate)? {
            return Ok(Some(RateChoice {
                source_hz,
                output_hz: rate,
                divisor: source_hz / rate,
            }));
        }
    }
    Ok(None)
}

/// Parse an exact numeric *source* label from AudioQualityFlyout. Quality
/// ceilings, generic badges, Properties metadata and AAC kbps are not rates.
pub fn parse_source_rate(text: &str) -> Option<u32> {
    let text = text.trim().replace(['\u{00a0}', '\u{202f}'], " ");
    let rate = text
        .strip_suffix(" ALAC")?
        .trim()
        .strip_suffix("kHz")?
        .trim();
    let (whole, fraction) = rate.split_once('.').unwrap_or((rate, ""));
    if whole.is_empty()
        || !whole.bytes().all(|c| c.is_ascii_digit())
        || (rate.contains('.') && fraction.is_empty())
        || fraction.len() > 3
        || !fraction.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let hz = whole
        .parse::<u32>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(if fraction.is_empty() {
            0
        } else {
            fraction
                .parse::<u32>()
                .ok()?
                .checked_mul(10u32.pow(3 - fraction.len() as u32))?
        })?;
    RATES.contains(&hz).then_some(hz)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub track_key: u64,
    pub endpoint_id: String,
    pub source_hz: u32,
    pub device_hz: u32,
    pub observed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Wait,
    AlreadyMatched,
    ChangeTo(u32),
}

#[derive(Default)]
pub struct Matcher {
    previous: Option<Observation>,
    stable_since_ms: u64,
}

pub const CONFIRMATION_MS: u64 = 400;

impl Matcher {
    pub fn invalidate(&mut self) {
        self.previous = None;
    }
    pub fn observe(&mut self, o: Observation, now_ms: u64) -> Decision {
        if o.endpoint_id.is_empty()
            || !RATES.contains(&o.source_hz)
            || now_ms < o.observed_ms
            || now_ms - o.observed_ms > 1500
        {
            self.invalidate();
            return Decision::Wait;
        }
        let continuous = self.previous.as_ref().is_some_and(|p| {
            p.track_key == o.track_key
                && p.endpoint_id == o.endpoint_id
                && p.source_hz == o.source_hz
                && o.observed_ms >= p.observed_ms
                && o.observed_ms - p.observed_ms <= 2000
        });
        if !continuous {
            self.stable_since_ms = o.observed_ms;
        }
        let stable = o.observed_ms - self.stable_since_ms >= CONFIRMATION_MS
            && self
                .previous
                .as_ref()
                .is_some_and(|p| p.observed_ms < o.observed_ms);
        let target = o.source_hz;
        let matched = o.device_hz == target;
        self.previous = Some(o);
        if matched {
            Decision::AlreadyMatched
        } else if stable {
            Decision::ChangeTo(target)
        } else {
            Decision::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn o(ms: u64) -> Observation {
        Observation {
            track_key: 1,
            endpoint_id: "endpoint-a".into(),
            source_hz: 96000,
            device_hz: 48000,
            observed_ms: ms,
        }
    }
    #[test]
    fn parses_only_exact_source_labels() {
        for (s, hz) in [
            ("96 kHz ALAC", 96000),
            ("44.1 kHz ALAC", 44100),
            ("44.100 kHz ALAC", 44100),
            ("192\u{00a0}kHz ALAC", 192000),
        ] {
            assert_eq!(parse_source_rate(s), Some(hz));
        }
        for s in [
            "Lossless",
            "Hi-Res Lossless (ALAC up to 24-bit/192 kHz)",
            "256 kbps AAC",
            "sample rate 96 kHz",
            "96 kHz",
            "0 kHz ALAC",
            "99999999999999999 kHz ALAC",
            "44.1001 kHz ALAC",
            "96 kHz ALAC extra",
            "48. kHz ALAC",
            "-48 kHz ALAC",
        ] {
            assert_eq!(parse_source_rate(s), None, "{s}");
        }
    }
    #[test]
    fn requires_two_fresh_matching_observations() {
        let mut m = Matcher::default();
        assert_eq!(m.observe(o(0), 0), Decision::Wait);
        assert_eq!(m.observe(o(600), 600), Decision::ChangeTo(96000));
    }
    #[test]
    fn rapid_observations_accumulate_confirmation_time() {
        let mut m = Matcher::default();
        for ms in [0, 100, 200, 300, 399] {
            assert_eq!(m.observe(o(ms), ms), Decision::Wait);
        }
        assert_eq!(m.observe(o(400), 400), Decision::ChangeTo(96000));
        assert_eq!(m.observe(o(400), 400), Decision::Wait);
    }
    #[test]
    fn reversed_or_disconnected_observations_restart_confirmation() {
        let mut m = Matcher::default();
        for ms in [100, 350, 200, 599, 3000, 3399] {
            assert_eq!(m.observe(o(ms), ms), Decision::Wait);
        }
        assert_eq!(m.observe(o(3400), 3400), Decision::ChangeTo(96000));
    }
    #[test]
    fn track_or_endpoint_change_invalidates_previous_evidence() {
        let mut m = Matcher::default();
        m.observe(o(0), 0);
        let mut n = o(600);
        n.track_key = 2;
        assert_eq!(m.observe(n, 600), Decision::Wait);
        let mut n = o(1200);
        n.track_key = 2;
        n.endpoint_id = "endpoint-b".into();
        assert_eq!(m.observe(n, 1200), Decision::Wait);
    }
    #[test]
    fn source_rate_changes_require_new_confirmation() {
        let mut m = Matcher::default();
        m.observe(o(0), 0);
        let mut n = o(600);
        n.source_hz = 44100;
        assert_eq!(m.observe(n.clone(), 600), Decision::Wait);
        n.observed_ms = 1200;
        assert_eq!(m.observe(n, 1200), Decision::ChangeTo(44100));
    }
    #[test]
    fn stale_duplicate_and_missing_observations_do_not_switch() {
        let mut m = Matcher::default();
        m.observe(o(0), 0);
        assert_eq!(m.observe(o(0), 600), Decision::Wait);
        assert_eq!(m.observe(o(600), 2200), Decision::Wait);
        m.observe(o(2400), 2400);
        m.invalidate();
        assert_eq!(m.observe(o(3000), 3000), Decision::Wait);
    }
    #[test]
    fn matching_current_rate_is_a_noop() {
        let mut m = Matcher::default();
        let mut n = o(0);
        n.device_hz = 96000;
        assert_eq!(m.observe(n, 0), Decision::AlreadyMatched);
    }
    #[test]
    fn integer_candidates_preserve_source_family_and_descend() {
        assert_eq!(
            integer_rate_candidates(192000),
            vec![
                192000, 96000, 64000, 48000, 32000, 24000, 16000, 12000, 8000
            ]
        );
        assert_eq!(
            integer_rate_candidates(176400),
            vec![176400, 88200, 44100, 22050, 11025]
        );
        assert_eq!(
            integer_rate_candidates(96000),
            vec![96000, 48000, 32000, 24000, 16000, 12000, 8000]
        );
        assert_eq!(
            integer_rate_candidates(88200),
            vec![88200, 44100, 22050, 11025]
        );
        assert_eq!(integer_rate_candidates(44100), vec![44100, 22050, 11025]);
        assert!(integer_rate_candidates(0).is_empty());
        assert!(integer_rate_candidates(12345).is_empty());
    }
    #[test]
    fn chooses_highest_available_integer_divisor() {
        let c = negotiate_integer_rate::<()>(192000, |rate| Ok([48000, 96000].contains(&rate)))
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            RateChoice {
                source_hz: 192000,
                output_hz: 96000,
                divisor: 2
            }
        );
        let c = negotiate_integer_rate::<()>(176400, |rate| Ok(rate == 44100))
            .unwrap()
            .unwrap();
        assert_eq!(c.divisor, 4);
        assert_eq!(c.output_hz, 44100);
    }
    #[test]
    fn setter_rejection_can_fall_back_to_already_active_rate() {
        let mut attempted = Vec::new();
        let active = 48000;
        let c = negotiate_integer_rate::<()>(96000, |rate| {
            attempted.push(rate);
            Ok(rate == active)
        })
        .unwrap()
        .unwrap();
        assert_eq!(attempted, vec![96000, 48000]);
        assert_eq!(c.output_hz, active);
        assert_eq!(c.divisor, 2);
    }
    #[test]
    fn no_cross_family_fallback_or_upsampling() {
        assert_eq!(
            negotiate_integer_rate::<()>(88200, |rate| Ok(rate == 48000)).unwrap(),
            None
        );
        assert_eq!(
            negotiate_integer_rate::<()>(48000, |rate| Ok(rate == 96000)).unwrap(),
            None
        );
        assert_eq!(
            negotiate_integer_rate::<()>(96000, |_| Ok(false)).unwrap(),
            None
        );
    }
    #[test]
    fn fatal_errors_never_trigger_another_write() {
        let mut attempted = Vec::new();
        let result = negotiate_integer_rate(192000, |rate| {
            attempted.push(rate);
            Err("rollback failed")
        });
        assert_eq!(result, Err("rollback failed"));
        assert_eq!(attempted, vec![192000]);
    }
    #[test]
    fn permits_non_power_of_two_integer_reductions() {
        let c = negotiate_integer_rate::<()>(96000, |rate| Ok([32000, 24000].contains(&rate)))
            .unwrap()
            .unwrap();
        assert_eq!(c.output_hz, 32000);
        assert_eq!(c.divisor, 3);
    }
}
