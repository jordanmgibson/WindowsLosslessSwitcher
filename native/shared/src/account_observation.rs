//! Cached store-account scope from an original current-user acquisition, never authentication.
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const VERSION: u32 = 3;
pub const RUNTIME_DLL_BASENAME: &str = "apple_account_observer_v3.dll";
pub const OBSERVATION_SOURCE: &str = "original_current_store_user_acquisition_return";
pub const PACKAGE: &str = "AppleInc.AppleMusicWin_1.1792.39942.0_x64__nzyj5cx40ttqa";
pub const MODULE_BYTES: usize = 29_421_432;
pub const UI_BYTES: usize = 3_216_768;
pub const UI_SHA256: [u8; 32] = [
    0xff, 0x03, 0xfb, 0x24, 0xb4, 0xc1, 0x5a, 0x38, 0xa7, 0x87, 0xae, 0x90, 0xa4, 0x0a, 0xc1, 0xa0,
    0xd8, 0x3f, 0xde, 0x0e, 0x79, 0x3e, 0x6e, 0x89, 0x57, 0xd7, 0xc7, 0xb5, 0xf7, 0x7f, 0x9e, 0x51,
];
pub const MODULE_SHA256: [u8; 32] = [
    0x5b, 0xd0, 0x72, 0xec, 0x6d, 0x5b, 0xa7, 0x22, 0xf7, 0x29, 0x45, 0x7d, 0xa4, 0x97, 0x1b, 0x3e,
    0x6f, 0x04, 0xe5, 0x50, 0xc8, 0x58, 0x55, 0x01, 0x8b, 0x00, 0xec, 0x47, 0x8a, 0x50, 0x95, 0x28,
];
pub const HELPER_RVA: usize = 0x9a0684;
pub const HELPER_PREFIX: [u8; 17] = [
    0x40, 0x53, 0x48, 0x83, 0xec, 0x50, 0x48, 0x8b, 0xd9, 0x0f, 0x57, 0xc0, 0x48, 0x8d, 0x4c, 0x24,
    0x28,
];

#[repr(C)]
pub struct AccountStartConfig {
    pub version: u32,
    pub controller_pid: u32,
    pub nonce: u64,
    pub ui_pid: u32,
    pub seconds: u32,
    pub ui_created: u64,
    pub state_path: [u16; 512],
    pub lease_path: [u16; 512],
    pub privacy_key: [u8; 32],
}
impl Drop for AccountStartConfig {
    fn drop(&mut self) {
        clear_key(&mut self.privacy_key);
    }
}
pub fn clear_key(key: &mut [u8; 32]) {
    for byte in key {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}
pub fn valid_config(config: &AccountStartConfig) -> bool {
    config.version == VERSION
        && config.controller_pid != 0
        && config.ui_pid != 0
        && config.controller_pid != config.ui_pid
        && config.ui_created != 0
        && config.nonce != 0
        && (1..=300).contains(&config.seconds)
        && config.privacy_key.iter().any(|byte| *byte != 0)
        && [&config.state_path, &config.lease_path]
            .into_iter()
            .all(|path| {
                path.iter()
                    .position(|unit| *unit == 0)
                    .is_some_and(|end| end > 0 && path[end..].iter().all(|unit| *unit == 0))
            })
        && config.state_path != config.lease_path
}
pub fn installed_path(path: &Path, program_files: &Path, module: bool) -> bool {
    path.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case(if module {
            "AMP.Services.dll"
        } else {
            "AppleMusic.exe"
        })
    }) && path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == PACKAGE)
        && path.parent().and_then(Path::parent).is_some_and(|parent| {
            parent
                .as_os_str()
                .eq_ignore_ascii_case(program_files.join("WindowsApps").as_os_str())
        })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountReport {
    pub active: bool,
    pub pinned_images_verified: bool,
    pub hook_installed: bool,
    pub hook_enabled: bool,
    pub calls_seen: u64,
    pub calls_forwarded: u64,
    pub normal_returned_calls: u64,
    pub original_unwound_calls: u64,
    pub in_flight_calls: u64,
    pub successful_nonzero_outputs: u64,
    pub zero_outputs: u64,
    pub crypto_failures: u64,
    pub output_read_failures: u64,
    pub lock_misses: u64,
    pub metadata_panics: u64,
    pub last_observed_tick: u64,
    pub account_scope: Option<String>,
    pub max_metadata_elapsed_us: u64,
    pub raw_account_identifier_reported: bool,
    pub cloud_authorization_verified: bool,
    pub automatic_download_authorized: bool,
}
impl AccountReport {
    pub fn forwarding_complete(&self) -> bool {
        self.in_flight_calls == 0
            && self.calls_seen == self.calls_forwarded
            && self
                .normal_returned_calls
                .checked_add(self.original_unwound_calls)
                == Some(self.calls_forwarded)
    }
    pub fn stopped_verified(&self) -> bool {
        !self.active && !self.hook_enabled && self.forwarding_complete()
    }
    pub fn privacy_valid(&self) -> bool {
        !self.raw_account_identifier_reported
            && !self.cloud_authorization_verified
            && !self.automatic_download_authorized
            && self.account_scope.as_ref().is_none_or(|scope| {
                scope.len() == 80
                    && scope.starts_with("account-hmac256-")
                    && scope[16..].bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountFrame {
    pub version: u32,
    pub nonce: u64,
    pub ui_pid: u32,
    pub ui_created: u64,
    pub tick_ms: u64,
    pub status: String,
    pub report: AccountReport,
}
impl AccountFrame {
    /// Ephemeral cached-account identity only, never cloud authorization.
    /// Callers must revalidate the live app generation and use this immediately.
    pub fn fresh_scope(&self, nonce: u64, generation: (u32, u64), now: u64) -> Option<&str> {
        (self.status == "observing_account_scope" && self.admitted(nonce, generation, now))
            .then_some(self.report.account_scope.as_deref())
            .flatten()
    }
    pub fn admitted(&self, nonce: u64, generation: (u32, u64), now: u64) -> bool {
        self.version == VERSION
            && self.nonce == nonce
            && nonce != 0
            && self.ui_pid == generation.0
            && generation.0 != 0
            && self.ui_created == generation.1
            && generation.1 != 0
            && self.tick_ms <= now
            && now - self.tick_ms <= 1500
            && self.report.pinned_images_verified
            && self.report.hook_installed
            && self.report.privacy_valid()
            && self.report.forwarding_complete()
            && self.report.last_observed_tick <= self.tick_ms
            && self.report.account_scope.as_ref().is_none_or(|_| {
                self.report.last_observed_tick != 0
                    && self.report.successful_nonzero_outputs != 0
                    && now - self.report.last_observed_tick <= 1500
            })
            && match self.status.as_str() {
                "observing_account_scope" => self.report.active && self.report.hook_enabled,
                "stopped" => self.report.stopped_verified(),
                "stop_failed" => true,
                _ => false,
            }
    }
}

/// Historical diagnostics, deliberately not a source of dispatch identity.
#[derive(Default, Serialize)]
pub struct AccountScopeHistory {
    pub qualified_poll_samples: u64,
    pub observed_scope_changes: u64,
    #[serde(skip)]
    previous_scope: Option<String>,
}
impl AccountScopeHistory {
    pub fn observe(&mut self, frame: &AccountFrame, nonce: u64, generation: (u32, u64), now: u64) {
        if let Some(scope) = frame.fresh_scope(nonce, generation, now) {
            self.qualified_poll_samples = self.qualified_poll_samples.saturating_add(1);
            if self
                .previous_scope
                .as_deref()
                .is_some_and(|previous| previous != scope)
            {
                self.observed_scope_changes = self.observed_scope_changes.saturating_add(1);
            }
            self.previous_scope = Some(scope.to_owned());
        }
    }
}
pub fn observe_returned_identifier(identifier: u64, observe: impl FnOnce(u64)) -> bool {
    // The original native call must already have returned before entry.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(identifier))).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_scope_and_history_distinguish_active_identity_from_100_terminal_or_invalid_frames() {
        for case in 0..100 {
            let good = AccountFrame {
                version: VERSION,
                nonce: 11,
                ui_pid: 42,
                ui_created: 7,
                tick_ms: 3000,
                status: "observing_account_scope".into(),
                report: AccountReport {
                    active: true,
                    pinned_images_verified: true,
                    hook_installed: true,
                    hook_enabled: true,
                    calls_seen: 1,
                    calls_forwarded: 1,
                    normal_returned_calls: 1,
                    successful_nonzero_outputs: 1,
                    last_observed_tick: 3000,
                    account_scope: Some(format!("account-hmac256-{}", "a".repeat(64))),
                    ..Default::default()
                },
            };
            let mut history = AccountScopeHistory::default();
            history.observe(&good, 11, (42, 7), 3000);
            assert!(good.fresh_scope(11, (42, 7), 3000).is_some());
            let mut bad = good.clone();
            match case % 10 {
                0 => {
                    bad.status = "stopped".into();
                    bad.report.active = false;
                    bad.report.hook_enabled = false;
                }
                1 => bad.status = "stop_failed".into(),
                2 => bad.nonce = 12,
                3 => bad.ui_created = 8,
                4 => bad.report.last_observed_tick = 1000,
                5 => bad.tick_ms = 3001,
                6 => bad.report.in_flight_calls = 1,
                7 => bad.report.account_scope = None,
                8 => bad.report.cloud_authorization_verified = true,
                _ => bad.report.hook_enabled = false,
            }
            assert!(bad.fresh_scope(11, (42, 7), 3000).is_none());
            history.observe(&bad, 11, (42, 7), 3000);
            assert_eq!(history.qualified_poll_samples, 1);
            let mut changed = good.clone();
            changed.report.account_scope = Some(format!("account-hmac256-{}", "b".repeat(64)));
            history.observe(&changed, 11, (42, 7), 3000);
            history.observe(&changed, 11, (42, 7), 3000);
            assert_eq!(history.observed_scope_changes, 1);
            assert_eq!(history.qualified_poll_samples, 3);
            assert!(changed.fresh_scope(11, (42, 7), 4501).is_none());
            let serialized = serde_json::to_string(&history).unwrap();
            assert!(!serialized.contains("account-hmac256"));
            assert!(!serialized.contains("previous_scope"));
        }
    }
    #[test]
    fn one_hundred_account_hosts_and_start_configs_reject_lookalikes_and_mixed_identity() {
        for case in 0..100 {
            let root = Path::new(r"C:\Program Files");
            let good = root
                .join("WindowsApps")
                .join(PACKAGE)
                .join("AppleMusic.exe");
            assert!(installed_path(&good, root, false));
            let bad = match case % 5 {
                0 => good.with_file_name("AMPLibraryAgent.exe"),
                1 => root
                    .join("WindowsApps")
                    .join(format!("{PACKAGE}-lookalike"))
                    .join("AppleMusic.exe"),
                2 => good.parent().unwrap().join("nested").join("AppleMusic.exe"),
                3 => Path::new(r"C:\Other")
                    .join("WindowsApps")
                    .join(PACKAGE)
                    .join("AppleMusic.exe"),
                _ => good.with_file_name("AMP.Services.dll"),
            };
            assert!(!installed_path(&bad, root, false));
            let mut config = AccountStartConfig {
                version: VERSION,
                controller_pid: 42,
                nonce: 1,
                ui_pid: 43,
                seconds: 1,
                ui_created: 10,
                state_path: [0; 512],
                lease_path: [0; 512],
                privacy_key: [7; 32],
            };
            config.state_path[0] = 65;
            config.lease_path[0] = 66;
            assert!(valid_config(&config));
            match case % 10 {
                0 => config.version += 1,
                1 => config.controller_pid = 0,
                2 => config.ui_pid = 42,
                3 => config.ui_created = 0,
                4 => config.nonce = 0,
                5 => config.seconds = 0,
                6 => config.seconds = 301,
                7 => config.privacy_key.fill(0),
                8 => config.state_path = config.lease_path,
                _ => config.lease_path.fill(65),
            };
            assert!(!valid_config(&config));
        }
        assert_eq!(std::mem::offset_of!(AccountStartConfig, privacy_key), 2080);
        assert_eq!(std::mem::size_of::<AccountStartConfig>(), 2112);
    }
    #[test]
    fn account_scope_needs_fresh_success_and_complete_forwarding() {
        let mut frame = AccountFrame {
            version: VERSION,
            nonce: 1,
            ui_pid: 42,
            ui_created: 7,
            tick_ms: 3000,
            status: "observing_account_scope".into(),
            report: AccountReport {
                active: true,
                pinned_images_verified: true,
                hook_installed: true,
                hook_enabled: true,
                calls_seen: 1,
                calls_forwarded: 1,
                normal_returned_calls: 1,
                successful_nonzero_outputs: 1,
                last_observed_tick: 3000,
                account_scope: Some(format!("account-hmac256-{}", "a".repeat(64))),
                ..Default::default()
            },
        };
        assert!(frame.admitted(1, (42, 7), 3000));
        frame.report.last_observed_tick = 1000;
        assert!(!frame.admitted(1, (42, 7), 3000));
        frame.report.last_observed_tick = 3000;
        frame.report.in_flight_calls = 1;
        assert!(!frame.admitted(1, (42, 7), 3000));
        frame.report.in_flight_calls = 0;
        frame.report.calls_forwarded = 0;
        assert!(!frame.admitted(1, (42, 7), 3000));
        let mut serialized = serde_json::to_value(frame).unwrap();
        serialized["report"]
            .as_object_mut()
            .unwrap()
            .remove("original_unwound_calls");
        assert!(serde_json::from_value::<AccountFrame>(serialized).is_err());
    }
    #[test]
    fn one_hundred_account_frames_fail_closed_on_identity_and_privacy_changes() {
        for case in 0..100 {
            let mut frame = AccountFrame {
                version: VERSION,
                nonce: case + 1,
                ui_pid: 42,
                ui_created: 10,
                tick_ms: 1000,
                status: "observing_account_scope".into(),
                report: AccountReport {
                    active: true,
                    pinned_images_verified: true,
                    hook_installed: true,
                    hook_enabled: true,
                    ..Default::default()
                },
            };
            assert!(frame.admitted(case + 1, (42, 10), 1000));
            match case % 10 {
                0 => frame.version += 1,
                1 => frame.nonce += 1,
                2 => frame.ui_pid += 1,
                3 => frame.ui_created += 1,
                4 => frame.tick_ms = 1001,
                5 => frame.tick_ms = 0,
                6 => frame.report.pinned_images_verified = false,
                7 => frame.report.raw_account_identifier_reported = true,
                8 => frame.report.cloud_authorization_verified = true,
                _ => frame.report.account_scope = Some("private account marker".into()),
            }
            assert!(!frame.admitted(case + 1, (42, 10), if case % 10 == 4 { 1000 } else { 2000 }));
        }
    }
    #[test]
    fn one_hundred_normal_returns_preserve_all_bits_even_on_metadata_panic() {
        for case in 0..100 {
            let calls = std::cell::Cell::new(0);
            let identifier = {
                calls.set(calls.get() + 1);
                (case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            };
            let panicked = observe_returned_identifier(identifier, |observed| {
                assert_eq!(observed, identifier);
                if case % 2 == 0 {
                    panic!("synthetic observer failure");
                }
            });
            assert_eq!(calls.get(), 1);
            assert_eq!(
                identifier,
                (case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            );
            assert_eq!(panicked, case % 2 == 0);
        }
    }
    #[test]
    fn one_hundred_forwarding_totals_include_original_unwinds_and_reject_incomplete_counts() {
        for case in 0..100 {
            let report = AccountReport {
                calls_seen: case + 1,
                calls_forwarded: case + 1,
                normal_returned_calls: case,
                original_unwound_calls: 1,
                ..Default::default()
            };
            assert!(report.forwarding_complete());
            assert!(report.stopped_verified());
            let mut bad = report.clone();
            match case % 4 {
                0 => bad.original_unwound_calls = 0,
                1 => bad.normal_returned_calls += 1,
                2 => bad.in_flight_calls = 1,
                _ => bad.calls_forwarded += 1,
            };
            assert!(!bad.forwarding_complete());
            assert!(!bad.stopped_verified());
        }
    }
}
