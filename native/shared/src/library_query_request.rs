//! Bounded request-shape observations only. No raw strings, unknown keys,
//! identifiers, account values or query text survive classification.
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use std::{
    collections::hash_map::DefaultHasher,
    fmt,
    hash::{Hash, Hasher},
};

pub const MAX_UTF16: usize = 8192;
const MAX_EVENTS: usize = 1024;
const MAX_DEPTH: usize = 12;
const MAX_CONTAINER: usize = 128;
const MAX_QUERIES: usize = 32;
pub const KEYS: [&str; 17] = [
    "dbid",
    "fid",
    "seqid",
    "fetch-kind",
    "fetch-options",
    "fetch-props-setting",
    "range-start",
    "range-count",
    "scoped-playlist-pid",
    "[scoped-descriptors]",
    "sortKey",
    "reverse-sort",
    "sort-descriptor-list",
    "filter-string",
    "filter-propIDs",
    "additional-propIDs",
    "return-kinds",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    Json,
    HexBinaryPlist,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Root {
    Dictionary,
    Array,
    #[default]
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Parsed,
    Oversized,
    InvalidUnicode,
    Malformed,
    Unknown,
}
#[derive(Clone, Copy, Default)]
pub struct NumericQuery {
    pub kind: Option<u8>,
    pub range_start: Option<u32>,
    pub range_count: Option<u32>,
}
pub struct Summary {
    pub framing: Framing,
    pub root: Root,
    pub outcome: Outcome,
    pub key_mask: u32,
    pub queries: Vec<NumericQuery>,
}
impl Summary {
    pub fn unknown(outcome: Outcome) -> Self {
        Self {
            framing: Framing::Unknown,
            root: Root::Other,
            outcome,
            key_mask: 0,
            queries: Vec::new(),
        }
    }
}
fn key_index(key: &str) -> Option<usize> {
    KEYS.iter().position(|candidate| *candidate == key)
}
fn key_hash(key: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    key.hash(&mut hash);
    hash.finish()
}
fn numeric(query: &mut NumericQuery, key: Option<usize>, value: Option<u64>) {
    match key {
        Some(3) => query.kind = value.and_then(|n| u8::try_from(n).ok()),
        Some(6) => query.range_start = value.filter(|n| *n <= 1_000_000).map(|n| n as u32),
        Some(7) => query.range_count = value.filter(|n| *n <= 1_000_000).map(|n| n as u32),
        _ => {}
    }
}
#[derive(Default)]
struct State {
    events: usize,
    root: Root,
    keys: u32,
    queries: Vec<NumericQuery>,
}
impl State {
    fn event(&mut self, depth: usize) -> Result<(), &'static str> {
        self.events += 1;
        if depth > MAX_DEPTH || self.events > MAX_EVENTS {
            Err("bounded request structure")
        } else {
            Ok(())
        }
    }
    fn query(&mut self, query: NumericQuery) -> Result<(), &'static str> {
        if self.queries.len() >= MAX_QUERIES {
            return Err("bounded query count");
        }
        self.queries.push(query);
        Ok(())
    }
}
struct Seed<'a> {
    state: &'a mut State,
    depth: usize,
    query: bool,
    number: bool,
}
struct Inspect<'a>(Seed<'a>);
impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Option<u64>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        self.state.event(self.depth).map_err(de::Error::custom)?;
        d.deserialize_any(Inspect(self))
    }
}
impl<'de> Visitor<'de> for Inspect<'_> {
    type Value = Option<u64>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bounded request value")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> Result<Self::Value, E> {
        Ok(self.0.number.then_some(n))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_string<E: de::Error>(self, _: String) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if self.0.depth == 0 {
            self.0.state.root = Root::Array;
        }
        let mut count = 0;
        while seq
            .next_element_seed(Seed {
                state: self.0.state,
                depth: self.0.depth + 1,
                query: self.0.depth == 0,
                number: false,
            })?
            .is_some()
        {
            count += 1;
            if count > MAX_CONTAINER {
                return Err(de::Error::custom("bounded array"));
            }
        }
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.0.depth == 0 {
            self.0.state.root = Root::Dictionary;
        }
        let mut seen = Vec::new();
        let mut query = NumericQuery::default();
        while let Some(key) = map.next_key::<String>()? {
            self.0
                .state
                .event(self.0.depth)
                .map_err(de::Error::custom)?;
            if key.len() > 512 || seen.len() >= MAX_CONTAINER {
                return Err(de::Error::custom("bounded keys"));
            }
            let hash = key_hash(&key);
            if seen.contains(&hash) {
                return Err(de::Error::custom("duplicate or colliding key"));
            }
            seen.push(hash);
            let index = key_index(&key);
            if self.0.query
                && let Some(index) = index
            {
                self.0.state.keys |= 1 << index;
            }
            let keep = self.0.query && matches!(index, Some(3 | 6 | 7));
            let value = map.next_value_seed(Seed {
                state: self.0.state,
                depth: self.0.depth + 1,
                query: false,
                number: keep,
            })?;
            if keep {
                numeric(&mut query, index, value);
            }
        }
        if self.0.query {
            self.0.state.query(query).map_err(de::Error::custom)?;
        }
        Ok(None)
    }
}

fn json(text: &str) -> Result<State, ()> {
    let mut state = State::default();
    let mut reader = serde_json::Deserializer::from_str(text);
    Seed {
        state: &mut state,
        depth: 0,
        query: true,
        number: false,
    }
    .deserialize(&mut reader)
    .map_err(|_| ())?;
    reader.end().map_err(|_| ())?;
    Ok(state)
}

#[cfg(windows)]
fn binary(bytes: &[u8]) -> Result<State, ()> {
    use plist::stream::{BinaryReader, Event};
    use std::io::Cursor;
    if !binary_preflight(bytes) {
        return Err(());
    }
    struct Frame {
        dictionary: bool,
        expected: usize,
        consumed: usize,
        query: bool,
        seen: Vec<u64>,
        pending: Option<usize>,
        numeric: NumericQuery,
    }
    let mut stack = Vec::<Frame>::new();
    let mut state = State::default();
    let mut roots = 0;
    for event in BinaryReader::new(Cursor::new(bytes)) {
        state.event(stack.len()).map_err(|_| ())?;
        let event = event.map_err(|_| ())?;
        if matches!(event, Event::EndCollection) {
            let done = stack.pop().ok_or(())?;
            if done.consumed != done.expected {
                return Err(());
            }
            if done.query {
                state.query(done.numeric).map_err(|_| ())?;
            }
            continue;
        }
        let root = stack.is_empty();
        let query = root || (stack.len() == 1 && !stack[0].dictionary);
        if root {
            roots += 1;
            if roots != 1 {
                return Err(());
            }
        }
        if let Some(parent) = stack.last_mut() {
            if parent.consumed >= parent.expected {
                return Err(());
            }
            if parent.dictionary && parent.consumed.is_multiple_of(2) {
                let Event::String(key) = &event else {
                    return Err(());
                };
                if key.len() > 512 {
                    return Err(());
                }
                let hash = key_hash(key);
                if parent.seen.contains(&hash) {
                    return Err(());
                }
                parent.seen.push(hash);
                parent.pending = key_index(key);
                if parent.query
                    && let Some(index) = parent.pending
                {
                    state.keys |= 1 << index;
                }
            } else if parent.dictionary && parent.query {
                let value = if let Event::Integer(n) = &event {
                    n.as_unsigned()
                } else {
                    None
                };
                numeric(&mut parent.numeric, parent.pending.take(), value);
            }
            parent.consumed += 1;
        }
        let container = match event {
            Event::StartArray(Some(n)) => Some((false, n)),
            Event::StartDictionary(Some(n)) => Some((true, n)),
            Event::StartArray(None) | Event::StartDictionary(None) => return Err(()),
            _ => None,
        };
        if root {
            state.root = match container {
                Some((true, _)) => Root::Dictionary,
                Some((false, _)) => Root::Array,
                None => Root::Other,
            };
        }
        if let Some((dictionary, n)) = container {
            if n > MAX_CONTAINER as u64 || stack.len() >= MAX_DEPTH {
                return Err(());
            }
            stack.push(Frame {
                dictionary,
                expected: n as usize * if dictionary { 2 } else { 1 },
                consumed: 0,
                query: query && dictionary,
                seen: Vec::new(),
                pending: None,
                numeric: NumericQuery::default(),
            });
        }
    }
    if roots != 1 || !stack.is_empty() {
        return Err(());
    }
    Ok(state)
}

// Validate every encoded object's storage before the streaming reader can
// allocate its declared string/reference count. No payload or key is exported.
#[cfg(windows)]
pub(crate) fn binary_preflight(bytes: &[u8]) -> bool {
    fn be(b: &[u8]) -> u64 {
        b.iter().fold(0, |n, b| (n << 8) | u64::from(*b))
    }
    if bytes.len() < 40 || bytes.get(..8) != Some(b"bplist00") {
        return false;
    }
    let trailer = &bytes[bytes.len() - 32..];
    if trailer[..6] != [0; 6]
        || !matches!(trailer[6], 1 | 2 | 4 | 8)
        || !matches!(trailer[7], 1 | 2 | 4 | 8)
    {
        return false;
    }
    let count = be(&trailer[8..16]);
    let root = be(&trailer[16..24]);
    let table = be(&trailer[24..32]);
    if count == 0 || count > 256 || root >= count || table < 8 || table >= bytes.len() as u64 - 32 {
        return false;
    }
    let table = table as usize;
    let count = count as usize;
    let width = usize::from(trailer[6]);
    let refs = usize::from(trailer[7]);
    if table.checked_add(count * width) != Some(bytes.len() - 32) {
        return false;
    }
    let mut offsets = Vec::with_capacity(count);
    for chunk in bytes[table..bytes.len() - 32].chunks(width) {
        let offset = be(chunk);
        if offset < 8 || offset >= table as u64 {
            return false;
        }
        offsets.push(offset as usize);
    }
    offsets.sort_unstable();
    if offsets.windows(2).any(|w| w[0] == w[1]) {
        return false;
    }
    offsets.push(table);
    for bounds in offsets.windows(2) {
        let mut p = bounds[0] + 1;
        let limit = bounds[1];
        let marker = bytes[bounds[0]];
        let tag = marker >> 4;
        let low = marker & 15;
        let n = if matches!(tag, 4 | 5 | 6 | 10 | 13) {
            if low < 15 {
                usize::from(low)
            } else {
                if p >= limit || bytes[p] >> 4 != 1 || bytes[p] & 15 > 3 {
                    return false;
                }
                let size = 1usize << (bytes[p] & 15);
                p += 1;
                if p + size > limit {
                    return false;
                }
                let value = be(&bytes[p..p + size]);
                p += size;
                let Ok(value) = usize::try_from(value) else {
                    return false;
                };
                value
            }
        } else {
            0
        };
        let length = match tag {
            0 if matches!(low, 0 | 8 | 9) => 0,
            1 if low <= 3 => 1usize << low,
            2 if matches!(low, 2 | 3) => 1usize << low,
            3 if low == 3 => 8,
            4 | 5 => n,
            6 => match n.checked_mul(2) {
                Some(v) => v,
                None => return false,
            },
            8 if low < 8 => usize::from(low) + 1,
            10 | 13 if n <= MAX_CONTAINER => match n
                .checked_mul(refs)
                .and_then(|v| v.checked_mul(if tag == 13 { 2 } else { 1 }))
            {
                Some(v) => v,
                None => return false,
            },
            _ => return false,
        };
        let Some(end) = p.checked_add(length).filter(|end| *end <= limit) else {
            return false;
        };
        if matches!(tag, 10 | 13)
            && bytes[p..end]
                .chunks(refs)
                .any(|reference| be(reference) >= count as u64)
        {
            return false;
        }
    }
    true
}

pub fn classify_utf16(units: &[u16]) -> Summary {
    if units.len() > MAX_UTF16 {
        return Summary::unknown(Outcome::Oversized);
    }
    let Ok(text) = String::from_utf16(units) else {
        return Summary::unknown(Outcome::InvalidUnicode);
    };
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let framing = if text.starts_with(['{', '[']) {
        Framing::Json
    } else if text
        .get(..16)
        .is_some_and(|p| p.eq_ignore_ascii_case("62706c6973743030"))
    {
        Framing::HexBinaryPlist
    } else {
        return Summary::unknown(Outcome::Unknown);
    };
    let parsed = match framing {
        Framing::Json => json(text),
        Framing::HexBinaryPlist => {
            if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Summary {
                    framing,
                    ..Summary::unknown(Outcome::Malformed)
                };
            }
            #[cfg(windows)]
            {
                let bytes: Vec<u8> = text
                    .as_bytes()
                    .chunks(2)
                    .map(|pair| {
                        u8::from_str_radix(std::str::from_utf8(pair).unwrap_or(""), 16).unwrap_or(0)
                    })
                    .collect();
                binary(&bytes)
            }
            #[cfg(not(windows))]
            {
                Err(())
            }
        }
        Framing::Unknown => unreachable!(),
    };
    match parsed {
        Ok(state) if state.root != Root::Other => Summary {
            framing,
            root: state.root,
            outcome: Outcome::Parsed,
            key_mask: state.keys,
            queries: state.queries,
        },
        _ => Summary {
            framing,
            ..Summary::unknown(Outcome::Malformed)
        },
    }
}

/// Metadata panic must not prevent the actual app request from being forwarded
/// exactly once. The original call is outside the unwind boundary.
pub fn observe_then_forward<R>(observe: impl FnOnce(), forward: impl FnOnce() -> R) -> (R, bool) {
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(observe)).is_err();
    (forward(), panicked)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KindCount {
    pub kind: u8,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_enum_name: Option<ReviewedFetchKind>,
}
/// Names from the reviewed agent's byte-enum formatter at RVA 0x56782c.
/// These name request categories only; they grant no schema or row authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewedFetchKind {
    #[serde(rename = "eMusicPlaylistDetails")]
    MusicPlaylistDetails,
    #[serde(rename = "eSidebarPlaylists")]
    SidebarPlaylists,
    #[serde(rename = "eFindLibraryItems")]
    FindLibraryItems,
}
fn reviewed_fetch_kind(kind: u8) -> Option<ReviewedFetchKind> {
    match kind {
        17 => Some(ReviewedFetchKind::MusicPlaylistDetails),
        104 => Some(ReviewedFetchKind::SidebarPlaylists),
        109 => Some(ReviewedFetchKind::FindLibraryItems),
        _ => None,
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryFetchReport {
    pub active: bool,
    pub pinned_image_verified: bool,
    pub hook_installed: bool,
    pub hook_enabled: bool,
    pub hooks_retained_until_agent_exit: bool,
    pub metadata_only: bool,
    pub requests_seen: u64,
    pub calls_forwarded: u64,
    #[serde(default)]
    pub returned_operation_canonical: u64,
    #[serde(default)]
    pub returned_operation_other: u64,
    #[serde(default)]
    pub returned_operation_missing: u64,
    #[serde(default)]
    pub failed_fetch_hresult: u64,
    pub metadata_panics: u64,
    pub lock_misses: u64,
    pub requests_parsed: u64,
    pub malformed_requests: u64,
    pub oversized_requests: u64,
    pub invalid_unicode_requests: u64,
    pub unknown_framing_requests: u64,
    pub json_requests: u64,
    pub binary_plist_requests: u64,
    pub dictionary_requests: u64,
    pub array_requests: u64,
    pub query_dictionary_count: u64,
    pub recognized_key_counts: [u64; 17],
    pub kind_counts: Vec<KindCount>,
    pub kind_slots_exhausted: u64,
    pub range_count_buckets: [u64; 8],
    pub range_start_buckets: [u64; 3],
    pub raw_request_saved: bool,
    pub result_observed: bool,
    pub account_or_identity_verified: bool,
    pub native_actions_requested: bool,
    pub supported_request_schema_verified: bool,
    pub query_key_semantics_verified: bool,
}
impl Default for LibraryFetchReport {
    fn default() -> Self {
        Self {
            active: false,
            pinned_image_verified: false,
            hook_installed: false,
            hook_enabled: false,
            hooks_retained_until_agent_exit: true,
            metadata_only: true,
            requests_seen: 0,
            calls_forwarded: 0,
            returned_operation_canonical: 0,
            returned_operation_other: 0,
            returned_operation_missing: 0,
            failed_fetch_hresult: 0,
            metadata_panics: 0,
            lock_misses: 0,
            requests_parsed: 0,
            malformed_requests: 0,
            oversized_requests: 0,
            invalid_unicode_requests: 0,
            unknown_framing_requests: 0,
            json_requests: 0,
            binary_plist_requests: 0,
            dictionary_requests: 0,
            array_requests: 0,
            query_dictionary_count: 0,
            recognized_key_counts: [0; 17],
            kind_counts: Vec::new(),
            kind_slots_exhausted: 0,
            range_count_buckets: [0; 8],
            range_start_buckets: [0; 3],
            raw_request_saved: false,
            result_observed: false,
            account_or_identity_verified: false,
            native_actions_requested: false,
            supported_request_schema_verified: false,
            query_key_semantics_verified: false,
        }
    }
}
impl LibraryFetchReport {
    pub fn observe(&mut self, summary: &Summary) {
        match summary.framing {
            Framing::Json => self.json_requests = self.json_requests.saturating_add(1),
            Framing::HexBinaryPlist => {
                self.binary_plist_requests = self.binary_plist_requests.saturating_add(1)
            }
            Framing::Unknown => {}
        }
        let counter = match summary.outcome {
            Outcome::Parsed => &mut self.requests_parsed,
            Outcome::Malformed => &mut self.malformed_requests,
            Outcome::Oversized => &mut self.oversized_requests,
            Outcome::InvalidUnicode => &mut self.invalid_unicode_requests,
            Outcome::Unknown => &mut self.unknown_framing_requests,
        };
        *counter = counter.saturating_add(1);
        if summary.outcome != Outcome::Parsed {
            return;
        }
        match summary.root {
            Root::Dictionary => {
                self.dictionary_requests = self.dictionary_requests.saturating_add(1)
            }
            Root::Array => self.array_requests = self.array_requests.saturating_add(1),
            Root::Other => {}
        }
        for (index, count) in self.recognized_key_counts.iter_mut().enumerate() {
            if summary.key_mask & (1 << index) != 0 {
                *count = count.saturating_add(1);
            }
        }
        self.query_dictionary_count = self
            .query_dictionary_count
            .saturating_add(summary.queries.len() as u64);
        for query in &summary.queries {
            if let Some(kind) = query.kind {
                if let Some(existing) = self.kind_counts.iter_mut().find(|entry| entry.kind == kind)
                {
                    existing.count = existing.count.saturating_add(1);
                } else if self.kind_counts.len() < 16 {
                    self.kind_counts.push(KindCount {
                        kind,
                        count: 1,
                        reviewed_enum_name: reviewed_fetch_kind(kind),
                    });
                    self.kind_counts.sort_by_key(|entry| entry.kind);
                } else {
                    self.kind_slots_exhausted = self.kind_slots_exhausted.saturating_add(1);
                }
            }
            let range = match query.range_count {
                Some(0) => 0,
                Some(1) => 1,
                Some(2..=16) => 2,
                Some(17..=64) => 3,
                Some(65..=256) => 4,
                Some(257..=1024) => 5,
                Some(_) => 6,
                None => 7,
            };
            self.range_count_buckets[range] = self.range_count_buckets[range].saturating_add(1);
            let start = match query.range_start {
                Some(0) => 0,
                Some(_) => 1,
                None => 2,
            };
            self.range_start_buckets[start] = self.range_start_buckets[start].saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reviewed_kind_labels_do_not_promote_schema_results_or_identity() {
        let mut report = LibraryFetchReport::default();
        report.observe(&inspect(
            r#"[{"fetch-kind":17},{"fetch-kind":104},{"fetch-kind":109},{"fetch-kind":7}]"#,
        ));
        assert_eq!(
            report
                .kind_counts
                .iter()
                .map(|entry| (entry.kind, entry.reviewed_enum_name))
                .collect::<Vec<_>>(),
            vec![
                (7, None),
                (17, Some(ReviewedFetchKind::MusicPlaylistDetails)),
                (104, Some(ReviewedFetchKind::SidebarPlaylists)),
                (109, Some(ReviewedFetchKind::FindLibraryItems))
            ]
        );
        let legacy: KindCount = serde_json::from_str(r#"{"kind":17,"count":2}"#).unwrap();
        assert_eq!(legacy.reviewed_enum_name, None);
        assert!(!report.supported_request_schema_verified);
        assert!(!report.query_key_semantics_verified);
        assert!(!report.account_or_identity_verified);
        assert!(!report.result_observed);
        assert!(!report.native_actions_requested);
        let unknown: KindCount = serde_json::from_str(r#"{"kind":7,"count":2}"#).unwrap();
        assert!(
            !serde_json::to_string(&unknown)
                .unwrap()
                .contains("reviewed_enum_name")
        );
    }
    fn inspect(s: &str) -> Summary {
        classify_utf16(&s.encode_utf16().collect::<Vec<_>>())
    }
    #[test]
    fn only_fixed_top_level_query_fields_survive_and_values_are_redacted() {
        let summary = inspect(
            r#"[{"fetch-kind":7,"range-count":50,"range-start":100,"filter-string":"PRIVATE_QUERY","PRIVATE_KEY":"PRIVATE_ACCOUNT"},{"fetch-kind":3,"nested":{"fetch-kind":255}}]"#,
        );
        assert_eq!(summary.outcome, Outcome::Parsed);
        assert_eq!(summary.queries.len(), 2);
        assert_eq!(summary.queries[0].kind, Some(7));
        assert_eq!(summary.queries[1].kind, Some(3));
        let mut report = LibraryFetchReport::default();
        report.observe(&summary);
        let text = serde_json::to_string(&report).unwrap();
        for private in ["PRIVATE_QUERY", "PRIVATE_KEY", "PRIVATE_ACCOUNT", "255"] {
            assert!(!text.contains(private));
        }
        assert_eq!(report.range_count_buckets[3], 1);
        assert!(!report.account_or_identity_verified);
    }
    #[test]
    fn duplicate_keys_bad_numbers_malformed_and_bounded_nesting_do_not_publish_partial_fields() {
        for s in [
            r#"{"fetch-kind":1,"fetch-kind":2}"#,
            r#"{"unknown":1,"unknown":2}"#,
            r#"{"fetch-kind":1} trailing"#,
            r#"{"fetch-kind":1,"value":[}"#,
        ] {
            let r = inspect(s);
            assert_eq!(r.outcome, Outcome::Malformed);
            assert_eq!(r.key_mask, 0);
            assert!(r.queries.is_empty());
        }
        let r = inspect(r#"{"fetch-kind":256,"range-count":-1,"range-start":1000001}"#);
        assert_eq!(r.outcome, Outcome::Parsed);
        assert!(r.queries[0].kind.is_none());
        assert!(r.queries[0].range_count.is_none());
        assert!(r.queries[0].range_start.is_none());
        let deep = format!("{}0{}", "[".repeat(20), "]".repeat(20));
        assert_eq!(inspect(&deep).outcome, Outcome::Malformed);
        assert_eq!(classify_utf16(&[0xd800]).outcome, Outcome::InvalidUnicode);
        assert_eq!(
            classify_utf16(&vec![32; MAX_UTF16 + 1]).outcome,
            Outcome::Oversized
        );
    }
    #[test]
    fn observer_panics_still_forward_original_once_and_preserve_its_result() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let args = [11_u64, 22, 33];
        let (status, panic) = observe_then_forward(
            || panic!("synthetic metadata error"),
            || {
                calls.set(calls.get() + 1);
                assert_eq!(args, [11, 22, 33]);
                -2147467259_i32
            },
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(status, -2147467259);
        assert!(panic);
        let (status, panic) = observe_then_forward(
            || {},
            || {
                calls.set(calls.get() + 1);
                1_i32
            },
        );
        assert_eq!(status, 1);
        assert!(!panic);
        assert_eq!(calls.get(), 2);
    }
    #[test]
    fn aggregation_caps_kind_storage_without_promoting_authority() {
        let mut report = LibraryFetchReport::default();
        for n in 0..32 {
            report.observe(&inspect(&format!(r#"{{"fetch-kind":{n}}}"#)));
        }
        assert_eq!(report.kind_counts.len(), 16);
        assert_eq!(report.kind_slots_exhausted, 16);
        assert!(!report.raw_request_saved);
        assert!(!report.result_observed);
        assert!(!report.native_actions_requested);
        assert!(serde_json::to_vec(&report).unwrap().len() < 4096);
    }
    #[test]
    fn excess_query_dictionaries_discard_all_partial_json_observations() {
        let query = r#"{"fetch-kind":7,"range-count":50}"#;
        let bounded = format!("[{}]", vec![query; MAX_QUERIES].join(","));
        assert_eq!(inspect(&bounded).queries.len(), MAX_QUERIES);
        let excessive = format!("[{}]", vec![query; MAX_QUERIES + 1].join(","));
        let summary = inspect(&excessive);
        assert_eq!(summary.outcome, Outcome::Malformed);
        assert_eq!(summary.key_mask, 0);
        assert!(summary.queries.is_empty());
    }
    #[cfg(windows)]
    #[test]
    fn shared_binary_references_cannot_expand_past_the_event_budget() {
        fn dag(fanout: u8) -> Vec<u8> {
            let mut bytes = b"bplist00".to_vec();
            let mut offsets = Vec::new();
            let mut object = |payload: &[u8]| {
                offsets.push(bytes.len() as u8);
                bytes.extend_from_slice(payload);
            };
            object(&[0xd2, 1, 2, 3, 4]);
            object(b"\x5afetch-kind");
            object(b"\x57payload");
            object(&[0x10, 7]);
            for child in [5, 6, 3] {
                let mut array = vec![0xaf, 0x10, fanout];
                array.extend(vec![child; fanout as usize]);
                object(&array);
            }
            let table = bytes.len() as u64;
            bytes.extend(offsets);
            bytes.extend([0, 0, 0, 0, 0, 0, 1, 1]);
            bytes.extend(7_u64.to_be_bytes());
            bytes.extend(0_u64.to_be_bytes());
            bytes.extend(table.to_be_bytes());
            bytes
        }
        let classify =
            |bytes: &[u8]| inspect(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(classify(&dag(2)).outcome, Outcome::Parsed);
        let excessive = dag(16);
        assert!(binary_preflight(&excessive));
        assert!(excessive.len() * 2 < MAX_UTF16);
        let summary = classify(&excessive);
        assert_eq!(summary.outcome, Outcome::Malformed);
        assert_eq!(summary.key_mask, 0);
        assert!(summary.queries.is_empty());
    }
    #[cfg(windows)]
    #[test]
    fn binary_plist_requests_are_preflight_bounded_and_match_json_observations() {
        use plist::stream::{BinaryWriter, Event, Writer};
        use std::io::Cursor;
        fn hex(events: Vec<Event<'_>>) -> String {
            let mut buffer = Cursor::new(Vec::new());
            let mut writer = BinaryWriter::new(&mut buffer);
            for e in events {
                writer.write(e).unwrap();
            }
            buffer
                .into_inner()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }
        let value = hex(vec![
            Event::StartDictionary(Some(2)),
            Event::String("fetch-kind".into()),
            Event::Integer(7.into()),
            Event::String("range-count".into()),
            Event::Integer(50.into()),
            Event::EndCollection,
        ]);
        let r = inspect(&value);
        assert_eq!(r.outcome, Outcome::Parsed);
        assert_eq!(r.framing, Framing::HexBinaryPlist);
        assert_eq!(r.queries[0].kind, Some(7));
        assert_eq!(r.queries[0].range_count, Some(50));
        let duplicate = hex(vec![
            Event::StartDictionary(Some(2)),
            Event::String("fetch-kind".into()),
            Event::Integer(1.into()),
            Event::String("fetch-kind".into()),
            Event::Integer(2.into()),
            Event::EndCollection,
        ]);
        assert_eq!(inspect(&duplicate).outcome, Outcome::Malformed);
        let mut bytes: Vec<u8> = value
            .as_bytes()
            .chunks(2)
            .map(|v| u8::from_str_radix(std::str::from_utf8(v).unwrap(), 16).unwrap())
            .collect();
        bytes[8] = 0x5f;
        bytes[9] = 0x13;
        bytes[10..18].fill(255);
        assert!(!binary_preflight(&bytes));
        assert_eq!(inspect("62706c6973743030zz").outcome, Outcome::Malformed);
    }
}
