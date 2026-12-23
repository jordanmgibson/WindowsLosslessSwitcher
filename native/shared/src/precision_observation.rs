//! Coarse original-call metadata only. No configuration, queue/source binding
//! or decoded precision is established by a matching call-local candidate.
use serde::{Deserialize, Serialize};

pub const MAX_SHAPES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecClass {
    Qlac,
    Alac,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlagClass {
    Zero,
    One,
    Two,
    Three,
    Four,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitsClass {
    Unspecified,
    Sixteen,
    Twenty,
    TwentyFour,
    ThirtyTwo,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsbdShape {
    pub codec: CodecClass,
    pub rate_hz: u32,
    pub channels: u32,
    pub flag_class: FlagClass,
    pub encoded_bits_class: BitsClass,
}
impl AsbdShape {
    pub fn classify(hz: f64, codec: u32, flags: u32, channels: u32, bits: u32) -> Option<Self> {
        let rate_hz = crate::matching::RATES
            .into_iter()
            .find(|rate| hz == f64::from(*rate))?;
        if !(1..=32).contains(&channels) {
            return None;
        }
        Some(Self {
            codec: if codec == u32::from_be_bytes(*b"qlac") {
                CodecClass::Qlac
            } else if codec == u32::from_be_bytes(*b"alac") {
                CodecClass::Alac
            } else {
                CodecClass::Other
            },
            rate_hz,
            channels,
            flag_class: match flags {
                0 => FlagClass::Zero,
                1 => FlagClass::One,
                2 => FlagClass::Two,
                3 => FlagClass::Three,
                4 => FlagClass::Four,
                _ => FlagClass::Other,
            },
            encoded_bits_class: match bits {
                0 => BitsClass::Unspecified,
                16 => BitsClass::Sixteen,
                20 => BitsClass::Twenty,
                24 => BitsClass::TwentyFour,
                32 => BitsClass::ThirtyTwo,
                _ => BitsClass::Other,
            },
        })
    }
    fn valid(&self) -> bool {
        crate::matching::RATES.contains(&self.rate_hz) && (1..=32).contains(&self.channels)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShapeCount {
    pub shape: AsbdShape,
    pub count: u64,
}

#[derive(Clone, Copy)]
pub enum CallKind {
    Queue,
    Format,
    Codec,
}
#[derive(Clone, Copy, Default)]
pub struct CallMetadata {
    pub relevant_property: bool,
    pub succeeded: bool,
    pub cookie_present: bool,
    pub buffer_qualified: bool,
    pub nested_queue: bool,
    pub cookie_matches_queue: bool,
    pub nested_format: bool,
    pub cookie_matches_format: bool,
    pub nested_chain_candidate: bool,
    pub tls_overflow: bool,
    pub shape: Option<AsbdShape>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrecisionReport {
    pub active: bool,
    pub pinned_image_verified: bool,
    pub hook_installed: bool,
    pub hook_enabled: bool,
    pub hooks_retained_until_agent_exit: bool,
    pub metadata_only: bool,
    pub calls_seen: u64,
    pub calls_forwarded: u64,
    pub in_flight_calls: u64,
    pub max_metadata_elapsed_us: u64,
    pub metadata_timing_measured: bool,
    pub metadata_observations: u64,
    pub metadata_panics: u64,
    pub lock_misses: u64,
    pub queue_set_calls: u64,
    pub format_get_calls: u64,
    pub codec_get_calls: u64,
    pub aqmc_calls: u64,
    pub fmti_calls: u64,
    pub acfi_calls: u64,
    pub other_property_calls: u64,
    pub successful_relevant_calls: u64,
    pub failed_relevant_calls: u64,
    pub unqualified_buffers: u64,
    pub fmti_with_cookie: u64,
    pub acfi_with_cookie: u64,
    pub fmti_nested_under_aqmc: u64,
    pub fmti_cookie_matches_aqmc: u64,
    pub acfi_nested_under_fmti: u64,
    pub acfi_cookie_matches_fmti: u64,
    pub acfi_cookie_matches_aqmc: u64,
    pub nested_chain_candidates: u64,
    pub tls_overflows: u64,
    pub asbd_shapes: Vec<ShapeCount>,
    pub shape_slots_exhausted: u64,
    pub raw_pointer_saved: bool,
    pub cookie_payload_read: bool,
    pub protection_payload_read: bool,
    pub audio_payload_read: bool,
    pub codec_configuration_provenance_verified: bool,
    pub queue_association_verified: bool,
    pub source_precision_verified: bool,
    pub decoded_pcm_verified: bool,
    pub lossless_delivery_verified: bool,
    pub native_actions_requested: bool,
}
impl Default for PrecisionReport {
    fn default() -> Self {
        Self {
            active: false,
            pinned_image_verified: false,
            hook_installed: false,
            hook_enabled: false,
            hooks_retained_until_agent_exit: true,
            metadata_only: true,
            calls_seen: 0,
            calls_forwarded: 0,
            in_flight_calls: 0,
            max_metadata_elapsed_us: 0,
            metadata_timing_measured: false,
            metadata_observations: 0,
            metadata_panics: 0,
            lock_misses: 0,
            queue_set_calls: 0,
            format_get_calls: 0,
            codec_get_calls: 0,
            aqmc_calls: 0,
            fmti_calls: 0,
            acfi_calls: 0,
            other_property_calls: 0,
            successful_relevant_calls: 0,
            failed_relevant_calls: 0,
            unqualified_buffers: 0,
            fmti_with_cookie: 0,
            acfi_with_cookie: 0,
            fmti_nested_under_aqmc: 0,
            fmti_cookie_matches_aqmc: 0,
            acfi_nested_under_fmti: 0,
            acfi_cookie_matches_fmti: 0,
            acfi_cookie_matches_aqmc: 0,
            nested_chain_candidates: 0,
            tls_overflows: 0,
            asbd_shapes: Vec::with_capacity(MAX_SHAPES),
            shape_slots_exhausted: 0,
            raw_pointer_saved: false,
            cookie_payload_read: false,
            protection_payload_read: false,
            audio_payload_read: false,
            codec_configuration_provenance_verified: false,
            queue_association_verified: false,
            source_precision_verified: false,
            decoded_pcm_verified: false,
            lossless_delivery_verified: false,
            native_actions_requested: false,
        }
    }
}
fn increment(value: &mut u64) {
    *value = value.saturating_add(1);
}
impl PrecisionReport {
    pub fn record(&mut self, kind: CallKind, event: CallMetadata) {
        increment(match kind {
            CallKind::Queue => &mut self.queue_set_calls,
            CallKind::Format => &mut self.format_get_calls,
            CallKind::Codec => &mut self.codec_get_calls,
        });
        if event.tls_overflow {
            increment(&mut self.tls_overflows);
        }
        if !event.relevant_property {
            increment(&mut self.other_property_calls);
            return;
        }
        increment(match kind {
            CallKind::Queue => &mut self.aqmc_calls,
            CallKind::Format => &mut self.fmti_calls,
            CallKind::Codec => &mut self.acfi_calls,
        });
        increment(if event.succeeded {
            &mut self.successful_relevant_calls
        } else {
            &mut self.failed_relevant_calls
        });
        if !event.buffer_qualified && !matches!(kind, CallKind::Queue) {
            increment(&mut self.unqualified_buffers);
        }
        match kind {
            CallKind::Format => {
                if event.cookie_present {
                    increment(&mut self.fmti_with_cookie);
                }
                if event.nested_queue {
                    increment(&mut self.fmti_nested_under_aqmc);
                }
                if event.cookie_matches_queue {
                    increment(&mut self.fmti_cookie_matches_aqmc);
                }
                if event.nested_chain_candidate
                    && event.succeeded
                    && event.buffer_qualified
                    && event.cookie_present
                    && event.nested_queue
                    && event.cookie_matches_queue
                {
                    increment(&mut self.nested_chain_candidates);
                }
            }
            CallKind::Codec => {
                if event.cookie_present {
                    increment(&mut self.acfi_with_cookie);
                }
                if event.nested_format {
                    increment(&mut self.acfi_nested_under_fmti);
                }
                if event.cookie_matches_format {
                    increment(&mut self.acfi_cookie_matches_fmti);
                }
                if event.cookie_matches_queue {
                    increment(&mut self.acfi_cookie_matches_aqmc);
                }
            }
            CallKind::Queue => {}
        }
        if let Some(shape) = event.shape.filter(|shape| {
            event.succeeded
                && event.buffer_qualified
                && !matches!(kind, CallKind::Queue)
                && shape.valid()
        }) {
            if let Some(found) = self
                .asbd_shapes
                .iter_mut()
                .find(|entry| entry.shape == shape)
            {
                increment(&mut found.count);
            } else if self.asbd_shapes.len() < MAX_SHAPES {
                self.asbd_shapes.push(ShapeCount { shape, count: 1 });
            } else {
                increment(&mut self.shape_slots_exhausted);
            }
        }
    }
    pub fn metadata_scope_only(&self) -> bool {
        self.metadata_only
            && self.hooks_retained_until_agent_exit
            && !self.raw_pointer_saved
            && !self.cookie_payload_read
            && !self.protection_payload_read
            && !self.audio_payload_read
            && !self.codec_configuration_provenance_verified
            && !self.queue_association_verified
            && !self.source_precision_verified
            && !self.decoded_pcm_verified
            && !self.lossless_delivery_verified
            && !self.native_actions_requested
            && self.asbd_shapes.len() <= MAX_SHAPES
            && self
                .asbd_shapes
                .iter()
                .all(|entry| entry.shape.valid() && entry.count != 0)
            && self.metadata_timing_measured == (self.metadata_observations != 0)
            && (self.metadata_observations != 0 || self.max_metadata_elapsed_us == 0)
    }
    pub fn stopped_verified(&self) -> bool {
        self.metadata_scope_only()
            && self.pinned_image_verified
            && !self.active
            && !self.hook_enabled
            && self.in_flight_calls == 0
            && self.calls_seen == self.calls_forwarded
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classification_never_interprets_qlac_flags_as_precision() {
        let shape = AsbdShape::classify(96000., u32::from_be_bytes(*b"qlac"), 3, 2, 0).unwrap();
        assert_eq!(shape.flag_class, FlagClass::Three);
        assert_eq!(shape.encoded_bits_class, BitsClass::Unspecified);
        for hz in [f64::NAN, f64::INFINITY, -1., 96000.5, 12345.] {
            assert!(AsbdShape::classify(hz, 0, 0, 2, 0).is_none());
        }
        for channels in [0, 33, u32::MAX] {
            assert!(AsbdShape::classify(96000., 0, 0, channels, 0).is_none());
        }
        let other = AsbdShape::classify(44100., u32::MAX, u32::MAX, 32, u32::MAX).unwrap();
        assert_eq!(other.codec, CodecClass::Other);
        assert_eq!(other.flag_class, FlagClass::Other);
        assert_eq!(other.encoded_bits_class, BitsClass::Other);
    }
    #[test]
    fn bounded_histogram_deduplicates_and_never_grants_authority() {
        let mut report = PrecisionReport::default();
        for channels in 1..=32 {
            report.record(
                CallKind::Format,
                CallMetadata {
                    relevant_property: true,
                    succeeded: true,
                    buffer_qualified: true,
                    nested_chain_candidate: true,
                    cookie_present: true,
                    nested_queue: true,
                    cookie_matches_queue: true,
                    shape: AsbdShape::classify(
                        96000.,
                        u32::from_be_bytes(*b"qlac"),
                        3,
                        channels,
                        0,
                    ),
                    ..Default::default()
                },
            );
        }
        assert_eq!(report.asbd_shapes.len(), MAX_SHAPES);
        assert_eq!(report.shape_slots_exhausted, 16);
        assert_eq!(report.nested_chain_candidates, 32);
        assert!(report.metadata_scope_only());
        assert!(!report.source_precision_verified);
        assert!(!report.queue_association_verified);
        let shape = report.asbd_shapes[0].shape;
        report.record(
            CallKind::Codec,
            CallMetadata {
                relevant_property: true,
                succeeded: true,
                buffer_qualified: true,
                shape: Some(shape),
                ..Default::default()
            },
        );
        assert_eq!(report.asbd_shapes[0].count, 2);
    }
    #[test]
    fn stop_requires_forwarding_drain_and_zero_callbacks_remain_unmeasured() {
        let mut report = PrecisionReport {
            pinned_image_verified: true,
            hook_installed: true,
            ..Default::default()
        };
        assert!(report.stopped_verified());
        assert!(!report.metadata_timing_measured);
        report.max_metadata_elapsed_us = 1;
        assert!(!report.metadata_scope_only());
        report.max_metadata_elapsed_us = 0;
        report.calls_seen = 1;
        assert!(!report.stopped_verified());
        report.calls_forwarded = 1;
        assert!(report.stopped_verified());
        report.in_flight_calls = 1;
        assert!(!report.stopped_verified());
        report.in_flight_calls = 0;
        report.hook_enabled = true;
        assert!(!report.stopped_verified());
        report.hook_enabled = false;
        report.source_precision_verified = true;
        assert!(!report.metadata_scope_only());
    }
    #[test]
    fn reports_reject_unknown_fields_and_unbounded_shapes() {
        let mut value = serde_json::to_value(PrecisionReport::default()).unwrap();
        value["cookie_bytes"] = serde_json::json!([]);
        assert!(serde_json::from_value::<PrecisionReport>(value).is_err());
        let mut report = PrecisionReport::default();
        let shape = AsbdShape::classify(48000., 0, 0, 2, 0).unwrap();
        report.asbd_shapes = vec![ShapeCount { shape, count: 1 }; MAX_SHAPES + 1];
        assert!(!report.metadata_scope_only());
    }
}
