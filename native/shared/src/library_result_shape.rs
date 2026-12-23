//! Experimental shape parsing only, not operation attribution or cloud proof.
//! No identifiers, error codes, unknown keys or string values survive parsing.
use serde::{
    Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use std::{
    collections::hash_map::DefaultHasher,
    fmt,
    hash::{Hash, Hasher},
};

pub const MAX_UTF16: usize = 8192;
const MAX_DEPTH: usize = 12;
const MAX_EVENTS: usize = 1024;
const MAX_CONTAINER: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Framing {
    Unknown,
    Json,
    HexBinaryPlist,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    ParsedShape,
    UnknownFraming,
    InvalidUnicode,
    Oversized,
    Malformed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    Null,
    Boolean,
    Integer,
    Real,
    String,
    Array,
    Dictionary,
    Data,
    Date,
    Uid,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegerClass {
    Zero,
    Nonzero,
}
#[derive(Clone, Copy, Debug, Serialize)]
pub struct FieldShape {
    pub present: bool,
    pub value_type: Option<ValueType>,
}
#[derive(Clone, Debug, Serialize)]
pub struct DomainMetadataShape {
    pub entries: usize,
    pub persistent_id: FieldShape,
    pub opened_pids: FieldShape,
    pub library_prefs: FieldShape,
    pub failure_info: FieldShape,
    pub last_modified_date: FieldShape,
    pub library_binary_path: FieldShape,
}
impl DomainMetadataShape {
    fn from_state(state: &State) -> Option<Self> {
        let field = |value: Option<Meta>| FieldShape {
            present: value.is_some(),
            value_type: value.map(|v| v.kind),
        };
        Some(Self {
            entries: state.domain_entries?,
            persistent_id: field(state.domain_fields[0]),
            opened_pids: field(state.domain_fields[1]),
            library_prefs: field(state.domain_fields[2]),
            failure_info: field(state.domain_fields[3]),
            last_modified_date: field(state.domain_fields[4]),
            library_binary_path: field(state.domain_fields[5]),
        })
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub framing: Framing,
    pub outcome: Outcome,
    pub root: Option<ValueType>,
    pub top_level_entries: Option<usize>,
    pub err: FieldShape,
    pub fid: FieldShape,
    pub response_dict: FieldShape,
    pub response_entries: Option<usize>,
    pub revision: FieldShape,
    pub domain_metadata: Option<DomainMetadataShape>,
    pub err_integer_class: Option<IntegerClass>,
    schema_verified: bool,
    operation_attribution_verified: bool,
    account_verified: bool,
    authentication_status_verified: bool,
    raw_values_saved: bool,
}
impl Summary {
    fn empty(framing: Framing, outcome: Outcome) -> Self {
        Self {
            framing,
            outcome,
            root: None,
            top_level_entries: None,
            err: FieldShape {
                present: false,
                value_type: None,
            },
            fid: FieldShape {
                present: false,
                value_type: None,
            },
            response_dict: FieldShape {
                present: false,
                value_type: None,
            },
            domain_metadata: None,
            response_entries: None,
            revision: FieldShape {
                present: false,
                value_type: None,
            },
            err_integer_class: None,
            schema_verified: false,
            operation_attribution_verified: false,
            account_verified: false,
            authentication_status_verified: false,
            raw_values_saved: false,
        }
    }
    fn parsed(framing: Framing, state: State) -> Self {
        let field = |value: Option<Meta>| FieldShape {
            present: value.is_some(),
            value_type: value.map(|v| v.kind),
        };
        Self {
            root: Some(ValueType::Dictionary),
            top_level_entries: Some(state.top_level_entries),
            err: field(state.fields[0]),
            fid: field(state.fields[1]),
            response_dict: field(state.fields[2]),
            response_entries: state.domain_entries,
            revision: field(state.fields[3]),
            domain_metadata: DomainMetadataShape::from_state(&state),
            err_integer_class: state.fields[0].and_then(|v| v.integer),
            ..Self::empty(framing, Outcome::ParsedShape)
        }
    }
}
#[derive(Clone, Copy)]
struct Meta {
    kind: ValueType,
    integer: Option<IntegerClass>,
}
impl Meta {
    fn kind(kind: ValueType) -> Self {
        Self {
            kind,
            integer: None,
        }
    }
    fn integer(zero: bool) -> Self {
        Self {
            kind: ValueType::Integer,
            integer: Some(if zero {
                IntegerClass::Zero
            } else {
                IntegerClass::Nonzero
            }),
        }
    }
}
#[derive(Default)]
struct State {
    events: usize,
    fields: [Option<Meta>; 4],
    top_level_entries: usize,
    domain_fields: [Option<Meta>; 6],
    domain_entries: Option<usize>,
    // Collected only by the explicit owned-Music result path. This value has
    // no Debug/Serialize representation and never enters the public Summary.
    music_scope_bits: Option<u64>,
}
impl State {
    fn event(&mut self, depth: usize) -> Result<(), ()> {
        self.events += 1;
        if depth > MAX_DEPTH || self.events > MAX_EVENTS {
            Err(())
        } else {
            Ok(())
        }
    }
}
fn field(key: &str) -> Option<usize> {
    match key {
        "err" => Some(0),
        "fid" => Some(1),
        "responseDict" => Some(2),
        "revision" => Some(3),
        _ => None,
    }
}
fn domain_field(key: &str) -> Option<usize> {
    match key {
        "persistent-id" => Some(0),
        "opened-PIDs" => Some(1),
        "library-prefs" => Some(2),
        "failure-info" => Some(3),
        "last-modified-date" => Some(4),
        "library-binary-path" => Some(5),
        _ => None,
    }
}
fn key_hash(key: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    key.hash(&mut hash);
    hash.finish()
}
fn admit_key(seen: &mut Vec<u64>, key: &str) -> Result<(), ()> {
    if key.len() > 512 || seen.len() >= MAX_CONTAINER {
        return Err(());
    }
    let hash = key_hash(key);
    if seen.contains(&hash) {
        return Err(());
    }
    seen.push(hash);
    Ok(())
}
struct Seed<'a> {
    state: &'a mut State,
    depth: usize,
    response_dictionary: bool,
}
struct Inspect<'a>(Seed<'a>);
impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Meta;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Meta, D::Error> {
        self.state
            .event(self.depth)
            .map_err(|_| de::Error::custom("bounded result structure"))?;
        d.deserialize_any(Inspect(self))
    }
}
impl<'de> Visitor<'de> for Inspect<'_> {
    type Value = Meta;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bounded result value")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> Result<Meta, E> {
        Ok(Meta::integer(n == 0))
    }
    fn visit_i64<E: de::Error>(self, n: i64) -> Result<Meta, E> {
        Ok(Meta::integer(n == 0))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Meta, E> {
        Ok(Meta::kind(ValueType::Real))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Meta, E> {
        Ok(Meta::kind(ValueType::Boolean))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Meta, E> {
        Ok(Meta::kind(ValueType::Null))
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Meta, E> {
        Ok(Meta::kind(ValueType::String))
    }
    fn visit_string<E: de::Error>(self, _: String) -> Result<Meta, E> {
        Ok(Meta::kind(ValueType::String))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Meta, A::Error> {
        let mut count = 0;
        while seq
            .next_element_seed(Seed {
                state: self.0.state,
                depth: self.0.depth + 1,
                response_dictionary: false,
            })?
            .is_some()
        {
            count += 1;
            if count > MAX_CONTAINER {
                return Err(de::Error::custom("bounded result array"));
            }
        }
        Ok(Meta::kind(ValueType::Array))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Meta, A::Error> {
        let mut seen = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            self.0
                .state
                .event(self.0.depth)
                .map_err(|_| de::Error::custom("bounded result keys"))?;
            admit_key(&mut seen, &key).map_err(|_| de::Error::custom("invalid result keys"))?;
            let value = map.next_value_seed(Seed {
                state: self.0.state,
                depth: self.0.depth + 1,
                response_dictionary: self.0.depth == 0 && key == "responseDict",
            })?;
            if self.0.depth == 0
                && let Some(which) = field(&key)
            {
                self.0.state.fields[which] = Some(value)
            }
            if self.0.response_dictionary
                && let Some(which) = domain_field(&key)
            {
                self.0.state.domain_fields[which] = Some(value)
            }
        }
        if self.0.depth == 0 {
            self.0.state.top_level_entries = seen.len();
        }
        if self.0.response_dictionary {
            self.0.state.domain_entries = Some(seen.len());
        }
        Ok(Meta::kind(ValueType::Dictionary))
    }
}
fn json(text: &str) -> Result<State, ()> {
    let mut state = State::default();
    let mut reader = serde_json::Deserializer::from_str(text);
    let root = Seed {
        state: &mut state,
        depth: 0,
        response_dictionary: false,
    }
    .deserialize(&mut reader)
    .map_err(|_| ())?;
    reader.end().map_err(|_| ())?;
    if root.kind != ValueType::Dictionary {
        return Err(());
    }
    Ok(state)
}

#[cfg(windows)]
fn binary(bytes: &[u8], collect_music_scope: bool) -> Result<State, ()> {
    use plist::stream::{BinaryReader, Event};
    use std::io::Cursor;
    if !crate::library_query_request::binary_preflight(bytes) {
        return Err(());
    }
    struct Frame {
        dictionary: bool,
        response_dictionary: bool,
        expected: usize,
        consumed: usize,
        seen: Vec<u64>,
        pending: Option<usize>,
    }
    let mut state = State::default();
    let mut stack = Vec::<Frame>::new();
    let mut roots = 0;
    for event in BinaryReader::new(Cursor::new(bytes)) {
        state.event(stack.len())?;
        let event = event.map_err(|_| ())?;
        if matches!(event, Event::EndCollection) {
            let done = stack.pop().ok_or(())?;
            if done.consumed != done.expected {
                return Err(());
            }
            continue;
        }
        let root = stack.is_empty();
        if root {
            roots += 1;
            if roots != 1 || !matches!(event, Event::StartDictionary(_)) {
                return Err(());
            }
        }
        let meta = match &event {
            Event::StartArray(Some(_)) => Meta::kind(ValueType::Array),
            Event::StartDictionary(Some(_)) => Meta::kind(ValueType::Dictionary),
            Event::Boolean(_) => Meta::kind(ValueType::Boolean),
            Event::Data(_) => Meta::kind(ValueType::Data),
            Event::Date(_) => Meta::kind(ValueType::Date),
            Event::Real(_) => Meta::kind(ValueType::Real),
            Event::String(_) => Meta::kind(ValueType::String),
            Event::Uid(_) => Meta::kind(ValueType::Uid),
            Event::Integer(n) => {
                Meta::integer(n.as_unsigned() == Some(0) || n.as_signed() == Some(0))
            }
            _ => return Err(()),
        };
        let top = stack.len() == 1;
        let mut response_child = false;
        if let Some(parent) = stack.last_mut() {
            if parent.consumed >= parent.expected {
                return Err(());
            }
            if parent.dictionary && parent.consumed.is_multiple_of(2) {
                let Event::String(key) = &event else {
                    return Err(());
                };
                admit_key(&mut parent.seen, key)?;
                parent.pending = if top {
                    field(key)
                } else if parent.response_dictionary {
                    domain_field(key)
                } else {
                    None
                };
            } else if parent.dictionary
                && let Some(which) = parent.pending.take()
            {
                if parent.response_dictionary {
                    state.domain_fields[which] = Some(meta);
                    if collect_music_scope && which == 0 {
                        state.music_scope_bits = match &event {
                            Event::Integer(n) => n
                                .as_unsigned()
                                .or_else(|| n.as_signed().map(|value| value as u64)),
                            _ => None,
                        };
                    }
                } else {
                    state.fields[which] = Some(meta);
                    response_child = which == 2;
                }
            }
            parent.consumed += 1;
        }
        let container = match event {
            Event::StartArray(Some(n)) => Some((false, n)),
            Event::StartDictionary(Some(n)) => Some((true, n)),
            _ => None,
        };
        if let Some((dictionary, n)) = container {
            if n > MAX_CONTAINER as u64 || stack.len() >= MAX_DEPTH {
                return Err(());
            }
            if root {
                state.top_level_entries = n as usize;
            }
            if response_child && dictionary {
                state.domain_entries = Some(n as usize);
            }
            stack.push(Frame {
                dictionary,
                response_dictionary: response_child && dictionary,
                expected: n as usize * if dictionary { 2 } else { 1 },
                consumed: 0,
                seen: Vec::new(),
                pending: None,
            });
        }
    }
    if roots != 1 || !stack.is_empty() {
        return Err(());
    }
    Ok(state)
}

/// Accepts borrowed UTF-16 only. It never retains request/result values or IDs.
pub fn classify_utf16(units: &[u16]) -> Summary {
    classify_inner(units, false).0
}

/// Only for the separately qualified, caller-owned Music-mask1 operation.
/// Parses once with the ordinary bounds, then supplies a domain-separated
/// fingerprint input to the native caller's hash function. Neither the ID nor
/// that input has a serializable/debug wrapper. JSON and passive observations
/// never qualify, and the public Summary retains its shape-only contract.
pub fn classify_owned_music_domain_utf16<T>(
    units: &[u16],
    fingerprint: impl FnOnce(&[u8]) -> T,
) -> (Summary, Option<T>) {
    let (summary, bits) = classify_inner(units, true);
    let fingerprint = bits.map(|bits| {
        let mut input = Vec::with_capacity(52);
        input.extend_from_slice(b"AppleWrapper.music-library-scope.v1\0");
        input.extend_from_slice(&1u32.to_le_bytes());
        input.extend_from_slice(&bits.to_le_bytes());
        fingerprint(&input)
    });
    (summary, fingerprint)
}

fn classify_inner(units: &[u16], collect_music_scope: bool) -> (Summary, Option<u64>) {
    if units.len() > MAX_UTF16 {
        return (Summary::empty(Framing::Unknown, Outcome::Oversized), None);
    }
    let Ok(text) = String::from_utf16(units) else {
        return (
            Summary::empty(Framing::Unknown, Outcome::InvalidUnicode),
            None,
        );
    };
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let framing = if text.starts_with(['{', '[']) {
        Framing::Json
    } else if text
        .get(..16)
        .is_some_and(|s| s.eq_ignore_ascii_case("62706c6973743030"))
    {
        Framing::HexBinaryPlist
    } else {
        return (
            Summary::empty(Framing::Unknown, Outcome::UnknownFraming),
            None,
        );
    };
    let parsed = match framing {
        Framing::Json => json(text),
        Framing::HexBinaryPlist => {
            if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return (Summary::empty(framing, Outcome::Malformed), None);
            }
            #[cfg(windows)]
            {
                let bytes: Vec<u8> = text
                    .as_bytes()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| {
                        u8::from_str_radix(std::str::from_utf8(pair).unwrap_or(""), 16).unwrap_or(0)
                    })
                    .collect();
                binary(&bytes, collect_music_scope)
            }
            #[cfg(not(windows))]
            {
                Err(())
            }
        }
        Framing::Unknown => unreachable!(),
    };
    match parsed {
        Ok(state) => {
            let bits = (collect_music_scope
                && framing == Framing::HexBinaryPlist
                && state.fields[0].is_some_and(|v| v.integer == Some(IntegerClass::Zero))
                && state.fields[2].is_some_and(|v| v.kind == ValueType::Dictionary)
                && state.domain_entries.is_some())
            .then_some(state.music_scope_bits)
            .flatten()
            .filter(|bits| *bits != 0);
            (Summary::parsed(framing, state), bits)
        }
        Err(()) => (Summary::empty(framing, Outcome::Malformed), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inspect(text: &str) -> Summary {
        classify_utf16(&text.encode_utf16().collect::<Vec<_>>())
    }
    fn no_fields(summary: &Summary) {
        assert!(!summary.err.present);
        assert!(!summary.fid.present);
        assert!(!summary.response_dict.present);
        assert!(summary.err.value_type.is_none());
        assert!(summary.fid.value_type.is_none());
        assert!(summary.response_dict.value_type.is_none());
        assert!(summary.err_integer_class.is_none());
        assert!(summary.root.is_none());
        assert!(summary.top_level_entries.is_none());
        assert!(summary.domain_metadata.is_none());
        assert!(summary.response_entries.is_none());
        assert!(!summary.revision.present);
        assert!(summary.revision.value_type.is_none());
    }
    #[test]
    fn only_top_level_field_shapes_survive_and_no_authority_is_granted() {
        let result = inspect(
            r#"{"err":-987654321,"fid":1234567890123,"SECRET_KEY":"PRIVATE_ACCOUNT@example.test","nested":{"err":0,"fid":"PRIVATE_ID"}}"#,
        );
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.root, Some(ValueType::Dictionary));
        assert_eq!(result.err.value_type, Some(ValueType::Integer));
        assert_eq!(result.fid.value_type, Some(ValueType::Integer));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Nonzero));
        let json = serde_json::to_string(&result).unwrap();
        for private in [
            "987654321",
            "1234567890123",
            "SECRET_KEY",
            "PRIVATE_ACCOUNT",
            "PRIVATE_ID",
        ] {
            assert!(!json.contains(private))
        }
        assert!(!result.schema_verified);
        assert!(!result.operation_attribution_verified);
        assert!(!result.account_verified);
        assert!(!result.authentication_status_verified);
        assert!(!result.raw_values_saved);
        let nested = inspect(r#"{"nested":{"err":0,"fid":1},"ERR":0,"FID":5}"#);
        assert_eq!(nested.outcome, Outcome::ParsedShape);
        assert!(!nested.err.present);
        assert!(!nested.fid.present);
    }
    #[test]
    fn integer_classes_preserve_signed_unsigned_boundaries_without_codes() {
        assert_eq!(
            inspect(r#"{"err":0}"#).err_integer_class,
            Some(IntegerClass::Zero)
        );
        for number in ["-9223372036854775808", "18446744073709551615", "-1", "1"] {
            let result = inspect(&format!(r#"{{"err":{number}}}"#));
            assert_eq!(result.err_integer_class, Some(IntegerClass::Nonzero));
        }
        for (value, kind) in [
            ("true", ValueType::Boolean),
            ("null", ValueType::Null),
            ("0.0", ValueType::Real),
            ("\"0\"", ValueType::String),
            ("[]", ValueType::Array),
            ("{}", ValueType::Dictionary),
        ] {
            let result = inspect(&format!(r#"{{"err":{value},"fid":{value}}}"#));
            assert_eq!(result.err.value_type, Some(kind));
            assert_eq!(result.fid.value_type, Some(kind));
            assert!(result.err_integer_class.is_none());
        }
    }
    #[test]
    fn malformed_duplicate_or_non_dictionary_roots_discard_all_partial_shape() {
        for input in [
            r#"{"err":0,"err":1}"#,
            r#"{"fid":1,"x":0,"x":2}"#,
            r#"{"err":0,"nested":{"x":1,"x":2}}"#,
            r#"{"err":0} trailing"#,
            r#"{"err":0,"bad":[}"#,
            r#"[{"err":0,"fid":1}]"#,
        ] {
            let result = inspect(input);
            assert_eq!(result.outcome, Outcome::Malformed, "{input}");
            no_fields(&result);
        }
        assert_eq!(inspect(r#"{"err":0}"#).outcome, Outcome::ParsedShape);
    }
    #[test]
    fn domain_envelope_counts_only_root_entries_without_retaining_metadata() {
        let result = inspect(
            r#"{"err":0,"responseDict":{"persistent-id":9876543210123,"library-binary-path":"PRIVATE_PATH","library-prefs":{"PRIVATE_KEY":"PRIVATE_ACCOUNT"},"nested":{"opened-PIDs":5}},"privateKey":"PRIVATE_VALUE"}"#,
        );
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.top_level_entries, Some(3));
        assert_eq!(result.response_dict.value_type, Some(ValueType::Dictionary));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Zero));
        let metadata = result.domain_metadata.as_ref().unwrap();
        assert_eq!(metadata.entries, 4);
        assert_eq!(metadata.persistent_id.value_type, Some(ValueType::Integer));
        assert_eq!(
            metadata.library_binary_path.value_type,
            Some(ValueType::String)
        );
        assert_eq!(
            metadata.library_prefs.value_type,
            Some(ValueType::Dictionary)
        );
        assert!(!metadata.opened_pids.present);
        let serialized = serde_json::to_string(&result).unwrap();
        for private in [
            "9876543210123",
            "account\"",
            "PRIVATE_",
            "privateKey",
            "nested",
        ] {
            assert!(!serialized.contains(private));
        }
        assert!(!result.schema_verified);
        assert!(!result.account_verified);
        assert!(!result.authentication_status_verified);
        let nested = inspect(r#"{"nested":{"responseDict":{"err":0}},"err":0}"#);
        assert_eq!(nested.top_level_entries, Some(2));
        assert!(!nested.response_dict.present);
        assert!(nested.domain_metadata.is_none());
        let sibling = inspect(r#"{"responseDict":{},"other":{"persistent-id":1}}"#);
        let metadata = sibling.domain_metadata.unwrap();
        assert_eq!(metadata.entries, 0);
        assert!(!metadata.persistent_id.present);
        let array = inspect(r#"{"responseDict":[{"persistent-id":1}]}"#);
        assert!(array.domain_metadata.is_none());
        let duplicate = inspect(r#"{"err":0,"responseDict":{"x":1,"x":2}}"#);
        assert_eq!(duplicate.outcome, Outcome::Malformed);
        no_fields(&duplicate);
        let empty = inspect("{}");
        assert_eq!(empty.top_level_entries, Some(0));
        assert!(!empty.response_dict.present);
    }
    #[test]
    fn revision_envelope_reports_structure_without_retaining_the_revision() {
        let result = inspect(r#"{"err":0,"revision":4294967295,"responseDict":{}}"#);
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.top_level_entries, Some(3));
        assert_eq!(result.revision.value_type, Some(ValueType::Integer));
        assert_eq!(result.response_entries, Some(0));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Zero));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("4294967295")
        );
        assert!(!result.schema_verified);
        assert!(!result.account_verified);
        let nested = inspect(r#"{"err":0,"responseDict":{"revision":123456789}}"#);
        assert!(!nested.revision.present);
        assert_eq!(nested.response_entries, Some(1));
        let duplicate = inspect(r#"{"err":0,"revision":1,"revision":2,"responseDict":{}}"#);
        assert_eq!(duplicate.outcome, Outcome::Malformed);
        no_fields(&duplicate);
        let scalar = inspect(r#"{"err":0,"revision":"PRIVATE_REVISION","responseDict":1}"#);
        assert_eq!(scalar.revision.value_type, Some(ValueType::String));
        assert!(scalar.response_entries.is_none());
        assert!(
            !serde_json::to_string(&scalar)
                .unwrap()
                .contains("PRIVATE_REVISION")
        );
    }
    #[test]
    fn unicode_framing_size_depth_key_and_event_bounds_are_enforced() {
        let result = classify_utf16(&[0xd800]);
        assert_eq!(result.outcome, Outcome::InvalidUnicode);
        no_fields(&result);
        let result = classify_utf16(&vec![32; MAX_UTF16 + 1]);
        assert_eq!(result.outcome, Outcome::Oversized);
        no_fields(&result);
        let result = inspect("private arbitrary result");
        assert_eq!(result.outcome, Outcome::UnknownFraming);
        no_fields(&result);
        let deep = format!(r#"{{"err":0,"x":{}0{}}}"#, "[".repeat(13), "]".repeat(13));
        assert_eq!(inspect(&deep).outcome, Outcome::Malformed);
        let too_many_keys = format!(
            "{{{}}}",
            (0..129)
                .map(|i| format!("\"k{i}\":0"))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(inspect(&too_many_keys).outcome, Outcome::Malformed);
        let long_key = format!("{{\"{}\":0}}", "x".repeat(513));
        assert_eq!(inspect(&long_key).outcome, Outcome::Malformed);
        let many_events = format!(
            r#"{{"err":0,"x":[{}]}}"#,
            vec![format!("[{}]", vec!["0"; 128].join(",")); 9].join(",")
        );
        assert!(many_events.len() < MAX_UTF16);
        assert_eq!(inspect(&many_events).outcome, Outcome::Malformed);
        for hex in ["62706c69737430300", "62706c6973743030XX"] {
            assert_eq!(inspect(hex).outcome, Outcome::Malformed)
        }
    }
    #[cfg(windows)]
    fn hex(events: Vec<plist::stream::Event<'_>>) -> String {
        use plist::stream::{BinaryWriter, Writer};
        use std::io::Cursor;
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = BinaryWriter::new(&mut bytes);
        for event in events {
            writer.write(event).unwrap()
        }
        bytes
            .into_inner()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[cfg(windows)]
    fn domain_hex(err: plist::stream::Event<'_>, id: plist::stream::Event<'_>) -> String {
        use plist::stream::Event as E;
        hex(vec![
            E::StartDictionary(Some(2)),
            E::String("err".into()),
            err,
            E::String("responseDict".into()),
            E::StartDictionary(Some(1)),
            E::String("persistent-id".into()),
            id,
            E::EndCollection,
            E::EndCollection,
        ])
    }

    #[cfg(windows)]
    fn scope_input(text: &str) -> (Summary, Option<Vec<u8>>) {
        classify_owned_music_domain_utf16(&text.encode_utf16().collect::<Vec<_>>(), |bytes| {
            bytes.to_vec()
        })
    }

    #[cfg(windows)]
    #[test]
    fn owned_music_scope_keeps_all_identifier_bits_without_changing_public_shape() {
        use plist::stream::Event as E;
        for (integer, expected) in [
            (1u64.into(), 1u64),
            (0x1234_5678_90ab_cdefu64.into(), 0x1234_5678_90ab_cdef),
            ((-1i64).into(), u64::MAX),
            (i64::MIN.into(), 1u64 << 63),
        ] {
            let input = domain_hex(E::Integer(0.into()), E::Integer(integer));
            let (summary, scope) = scope_input(&input);
            let scope = scope.unwrap();
            let separator = b"AppleWrapper.music-library-scope.v1\0";
            assert_eq!(&scope[..separator.len()], separator);
            assert_eq!(
                &scope[separator.len()..separator.len() + 4],
                &1u32.to_le_bytes()
            );
            assert_eq!(&scope[separator.len() + 4..], &expected.to_le_bytes());
            let serialized = serde_json::to_string(&summary).unwrap();
            assert_eq!(serialized, serde_json::to_string(&inspect(&input)).unwrap());
            if expected > 100 {
                assert!(!serialized.contains(&expected.to_string()));
            }
            assert!(!serialized.contains("fingerprint"));
            assert!(!summary.schema_verified);
            assert!(!summary.account_verified);
        }
    }

    #[cfg(windows)]
    #[test]
    fn owned_music_scope_requires_success_direct_integer_and_reviewed_framing() {
        use plist::stream::Event as E;
        for (err, id) in [
            (E::Integer(1.into()), E::Integer(99.into())),
            (E::Integer((-1).into()), E::Integer(99.into())),
            (E::Boolean(false), E::Integer(99.into())),
            (E::Real(0.0), E::Integer(99.into())),
            (E::Integer(0.into()), E::Integer(0.into())),
            (E::Integer(0.into()), E::Real(99.0)),
            (E::Integer(0.into()), E::String("PRIVATE_ID".into())),
            (E::Integer(0.into()), E::Boolean(true)),
        ] {
            assert!(scope_input(&domain_hex(err, id)).1.is_none());
        }
        for input in [
            r#"{"err":0,"responseDict":{"persistent-id":99}}"#,
            "62706c6973743030XX",
            "unreviewed text",
        ] {
            assert!(scope_input(input).1.is_none());
        }
        assert!(
            classify_owned_music_domain_utf16(&[0xd800], |_| ())
                .1
                .is_none()
        );
        assert!(
            classify_owned_music_domain_utf16(&vec![32; MAX_UTF16 + 1], |_| ())
                .1
                .is_none()
        );
        let sibling = hex(vec![
            E::StartDictionary(Some(3)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(0)),
            E::EndCollection,
            E::String("sibling".into()),
            E::StartDictionary(Some(1)),
            E::String("persistent-id".into()),
            E::Integer(99.into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        assert!(scope_input(&sibling).1.is_none());
        let nested = hex(vec![
            E::StartDictionary(Some(2)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(1)),
            E::String("nested".into()),
            E::StartDictionary(Some(1)),
            E::String("persistent-id".into()),
            E::Integer(99.into()),
            E::EndCollection,
            E::EndCollection,
            E::EndCollection,
        ]);
        assert!(scope_input(&nested).1.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn owned_music_scope_discards_partial_duplicate_trailing_and_wide_integer_results() {
        use plist::stream::Event as E;
        let duplicate = hex(vec![
            E::StartDictionary(Some(2)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(2)),
            E::String("persistent-id".into()),
            E::Integer(99.into()),
            E::String("persistent-id".into()),
            E::Integer(100.into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        assert!(scope_input(&duplicate).1.is_none());
        let good = domain_hex(E::Integer(0.into()), E::Integer(99.into()));
        assert!(scope_input(&(good + "00")).1.is_none());
        let wide = domain_hex(E::Integer(0.into()), E::Integer(u64::MAX.into()));
        // The existing storage preflight admits at most8-byte integers. Native
        // high-bit IDs use signed64 storage; do not broaden that limit to16.
        assert!(scope_input(&wide).1.is_none());
        let mut bytes: Vec<_> = wide
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        let at = bytes
            .windows(17)
            .position(|part| part[0] == 0x14 && part[1..9] == [0; 8] && part[9..] == [255; 8])
            .unwrap();
        bytes[at + 1..at + 17].fill(0);
        bytes[at + 8] = 1; //2^64, outside both supported integer domains.
        let input: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(scope_input(&input).1.is_none());
    }
    #[cfg(windows)]
    #[test]
    fn binary_plist_shapes_match_json_and_keep_private_values_out() {
        use plist::stream::Event as E;
        let input = hex(vec![
            E::StartDictionary(Some(3)),
            E::String("err".into()),
            E::Integer((-1).into()),
            E::String("fid".into()),
            E::String("PRIVATE_FID".into()),
            E::String("nested".into()),
            E::StartDictionary(Some(1)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        let result = inspect(&input);
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.framing, Framing::HexBinaryPlist);
        assert_eq!(result.err.value_type, Some(ValueType::Integer));
        assert_eq!(result.fid.value_type, Some(ValueType::String));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Nonzero));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("PRIVATE_FID")
        );
        let duplicate = hex(vec![
            E::StartDictionary(Some(2)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("err".into()),
            E::Integer(1.into()),
            E::EndCollection,
        ]);
        let result = inspect(&duplicate);
        assert_eq!(result.outcome, Outcome::Malformed);
        no_fields(&result);
        let array = hex(vec![
            E::StartArray(Some(1)),
            E::StartDictionary(Some(1)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        let result = inspect(&array);
        assert_eq!(result.outcome, Outcome::Malformed);
        no_fields(&result);
    }
    #[cfg(windows)]
    #[test]
    fn binary_domain_envelope_matches_json_and_rejects_partial_data() {
        use plist::stream::Event as E;
        let input = hex(vec![
            E::StartDictionary(Some(2)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(1)),
            E::String("library-binary-path".into()),
            E::String("PRIVATE_VALUE".into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        let result = inspect(&input);
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.top_level_entries, Some(2));
        assert_eq!(result.response_dict.value_type, Some(ValueType::Dictionary));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Zero));
        let metadata = result.domain_metadata.as_ref().unwrap();
        assert_eq!(metadata.entries, 1);
        assert_eq!(
            metadata.library_binary_path.value_type,
            Some(ValueType::String)
        );
        assert!(!metadata.persistent_id.present);
        assert!(!serde_json::to_string(&result).unwrap().contains("PRIVATE_"));
        let duplicate = hex(vec![
            E::StartDictionary(Some(3)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("responseDict".into()),
            E::String("PRIVATE_VALUE".into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(0)),
            E::EndCollection,
            E::EndCollection,
        ]);
        let invalid = inspect(&duplicate);
        assert_eq!(invalid.outcome, Outcome::Malformed);
        no_fields(&invalid);
    }
    #[cfg(windows)]
    #[test]
    fn binary_revision_envelope_matches_json_and_discards_partial_fields() {
        use plist::stream::Event as E;
        let input = hex(vec![
            E::StartDictionary(Some(3)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("revision".into()),
            E::Integer(u32::MAX.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(0)),
            E::EndCollection,
            E::EndCollection,
        ]);
        let result = inspect(&input);
        assert_eq!(result.outcome, Outcome::ParsedShape);
        assert_eq!(result.revision.value_type, Some(ValueType::Integer));
        assert_eq!(result.response_entries, Some(0));
        assert_eq!(result.top_level_entries, Some(3));
        assert_eq!(result.err_integer_class, Some(IntegerClass::Zero));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("4294967295")
        );
        let broken = hex(vec![
            E::StartDictionary(Some(3)),
            E::String("err".into()),
            E::Integer(0.into()),
            E::String("revision".into()),
            E::Integer(123456789.into()),
            E::String("responseDict".into()),
            E::StartDictionary(Some(2)),
            E::String("duplicate".into()),
            E::Integer(1.into()),
            E::String("duplicate".into()),
            E::Integer(2.into()),
            E::EndCollection,
            E::EndCollection,
        ]);
        let invalid = inspect(&broken);
        assert_eq!(invalid.outcome, Outcome::Malformed);
        no_fields(&invalid);
    }
    #[cfg(windows)]
    #[test]
    fn compact_binary_dag_expansion_and_cyclic_or_truncated_storage_are_bounded() {
        fn dag(fanout: u8) -> Vec<u8> {
            let mut bytes = b"bplist00".to_vec();
            let mut offsets = Vec::new();
            let mut object = |data: &[u8]| {
                offsets.push(bytes.len() as u8);
                bytes.extend(data)
            };
            object(&[0xd2, 1, 2, 3, 6]);
            object(&[0x53, b'e', b'r', b'r']);
            object(&[0x51, b'x']);
            object(&[0x10, 0]);
            for child in [3, 4, 5] {
                let mut array = vec![0xaf, 0x10, fanout];
                array.extend(vec![child; fanout as usize]);
                object(&array)
            }
            let table = bytes.len() as u64;
            bytes.extend(offsets);
            bytes.extend([0, 0, 0, 0, 0, 0, 1, 1]);
            bytes.extend(7_u64.to_be_bytes());
            bytes.extend(0_u64.to_be_bytes());
            bytes.extend(table.to_be_bytes());
            bytes
        }
        let encode = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(inspect(&encode(&dag(2))).outcome, Outcome::ParsedShape);
        let excessive = dag(16);
        assert!(crate::library_query_request::binary_preflight(&excessive));
        let result = inspect(&encode(&excessive));
        assert_eq!(result.outcome, Outcome::Malformed);
        no_fields(&result);
        let mut cycle = dag(2);
        cycle[11] = 0;
        let result = inspect(&encode(&cycle));
        assert_eq!(result.outcome, Outcome::Malformed);
        no_fields(&result);
        let mut truncated = dag(2);
        truncated.truncate(truncated.len() - 1);
        assert_eq!(inspect(&encode(&truncated)).outcome, Outcome::Malformed);
    }
}
