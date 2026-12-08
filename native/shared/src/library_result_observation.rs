//! Aggregate call-local result shapes only; never library or account authority.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryResultReport {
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
    pub metadata_observations: u64,
    pub qualified_fetch_calls: u64,
    pub successful_outputs: u64,
    pub failed_hresult_outputs: u64,
    pub invalid_outputs: u64,
    pub unqualified_calls: u64,
    pub metadata_panics: u64,
    pub lock_misses: u64,
    pub parsed_results: u64,
    pub malformed_results: u64,
    pub oversized_results: u64,
    pub unknown_results: u64,
    pub invalid_unicode_results: u64,
    pub err_zero: u64,
    pub err_nonzero: u64,
    pub err_unknown: u64,
    pub fid_present: u64,
    pub raw_result_saved: bool,
    pub request_association_verified: bool,
    pub account_or_identity_verified: bool,
    pub native_actions_requested: bool,
    pub supported_result_schema_verified: bool,
}
impl Default for LibraryResultReport {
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
            metadata_observations: 0,
            qualified_fetch_calls: 0,
            successful_outputs: 0,
            failed_hresult_outputs: 0,
            invalid_outputs: 0,
            unqualified_calls: 0,
            metadata_panics: 0,
            lock_misses: 0,
            parsed_results: 0,
            malformed_results: 0,
            oversized_results: 0,
            unknown_results: 0,
            invalid_unicode_results: 0,
            err_zero: 0,
            err_nonzero: 0,
            err_unknown: 0,
            fid_present: 0,
            raw_result_saved: false,
            request_association_verified: false,
            account_or_identity_verified: false,
            native_actions_requested: false,
            supported_result_schema_verified: false,
        }
    }
}
impl LibraryResultReport {
    pub fn metadata_scope_only(&self) -> bool {
        self.metadata_only
            && self.hooks_retained_until_agent_exit
            && !self.raw_result_saved
            && !self.request_association_verified
            && !self.account_or_identity_verified
            && !self.native_actions_requested
            && !self.supported_result_schema_verified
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
    fn stop_requires_disabled_drained_forwarded_metadata_only_scope() {
        let mut report = LibraryResultReport {
            pinned_image_verified: true,
            hook_installed: true,
            ..Default::default()
        };
        assert!(report.stopped_verified());
        report.in_flight_calls = 1;
        assert!(!report.stopped_verified());
        report.in_flight_calls = 0;
        report.calls_seen = 1;
        assert!(!report.stopped_verified());
        report.calls_forwarded = 1;
        assert!(report.stopped_verified());
        report.active = true;
        assert!(!report.stopped_verified());
        report.active = false;
        report.hook_enabled = true;
        assert!(!report.stopped_verified());
        report.hook_enabled = false;
        report.account_or_identity_verified = true;
        assert!(!report.stopped_verified());
    }
    #[test]
    fn result_report_never_accepts_unknown_fields() {
        let mut report = serde_json::to_value(LibraryResultReport::default()).unwrap();
        report["unknown_result_value"] = serde_json::json!("private");
        assert!(serde_json::from_value::<LibraryResultReport>(report).is_err());
    }
}
