//! Serde types for the public addon protocol.
//!
//! These are original, clean-room definitions written from the protocol
//! facts documented in `docs/TECHNICAL_AUDIT.md`. Unknown fields sent by
//! third-party addons are ignored (serde's default), so newer protocol
//! extensions degrade gracefully instead of failing to parse.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Deserialize a field that addons send as either a JSON string or a JSON
/// number (observed in the wild for `imdbRating` and `releaseInfo`) into
/// `Option<String>`. Numbers are rendered without a trailing `.0` when
/// integral, so `2014` and `"2014"` compare equal.
fn flexible_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrNumber {
        String(String),
        Int(i64),
        Float(f64),
    }

    Ok(match Option::<StringOrNumber>::deserialize(deserializer)? {
        None => None,
        // Ratings/release info/subtitle ids are short; a megabyte
        // "rating" is hostile bulk, not data (A3).
        Some(StringOrNumber::String(s)) if s.len() > 8_192 => None,
        Some(StringOrNumber::String(s)) => Some(s),
        Some(StringOrNumber::Int(n)) => Some(n.to_string()),
        Some(StringOrNumber::Float(n)) => Some(if n.fract() == 0.0 {
            format!("{}", n as i64)
        } else {
            n.to_string()
        }),
    })
}

/// Like [`flexible_string`], but a wrong-typed value (object,
/// array, bool) degrades to `None` instead of failing the whole
/// item. For optional subtitle metadata (Team 13b): a junk
/// `SubEncoding` must not salvage-drop an otherwise usable
/// subtitle.
fn tolerant_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(s)) if s.len() <= 8_192 => Some(s),
        Some(serde_json::Value::Number(n)) => Some(match n.as_i64() {
            Some(i) => i.to_string(),
            None => n.to_string(),
        }),
        _ => None,
    })
}

/// Item caps for addon-supplied arrays. A 4 MiB body can carry ~100k
/// tiny items; without caps one hostile/buggy addon can flood the UI
/// and player. Caps keep the first items (addons order by relevance)
/// and are far above legitimate counts.
pub const MAX_CATALOG_METAS: usize = 1_000;
pub const MAX_STREAMS: usize = 512;
pub const MAX_SUBTITLES: usize = 512;
pub const MAX_VIDEOS: usize = 10_000;
pub const MAX_MANIFEST_CATALOGS: usize = 512;
pub const MAX_MANIFEST_RESOURCES: usize = 64;

/// Work budget for one salvage array (A3). Retained caps alone do
/// not bound parse work: malformed items and exact duplicates never
/// trip the retained cap, so a 4 MiB body of tiny junk items forced
/// conversion of every one (probe: 500k malformed metas, ~1-2 s
/// debug; 50k duplicate streams all converted and compared).
/// Examination is therefore budgeted too — at most this many items
/// are converted; the tail is skipped with `IgnoredAny` (token scan
/// only, no allocation or conversion) so trailing fields such as
/// cache hints still parse. The budget is 4x the retained cap, far
/// above legitimate malformed/duplicate rates.
fn examined_budget(cap: usize) -> usize {
    cap.saturating_mul(4).clamp(256, 16_384)
}

/// Per-item budgets for the intermediate `Value` a salvage item is
/// buffered as (buffering is what lets a malformed item be skipped
/// without desyncing the stream). Without them one item could carry
/// the whole blowup itself — e.g. a meta with 500k genres was fully
/// materialized before `flexible_string_vec` capped it. Arrays/maps
/// past these bounds are truncated (tail skipped, item retained),
/// strings past the cumulative byte budget become `null` (an
/// optional field degrades to absent; a required field drops the
/// item), and nodes past the node budget become `null`. Bounds sit
/// above every validate-time cap in `transport.rs`, so A2 manifest
/// rejection still fires on retained contents instead of being
/// silently truncated away.
const MAX_ITEM_NODES: usize = 8_192;
const MAX_ITEM_STRING_BYTES: usize = 256 * 1024;
const MAX_ITEM_ARRAY: usize = 1_024;
const MAX_ITEM_MAP: usize = 256;
const MAX_ITEM_KEY_BYTES: usize = 1_024;

struct ItemBudget {
    nodes: Cell<usize>,
    string_bytes: Cell<usize>,
}

impl ItemBudget {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            nodes: Cell::new(MAX_ITEM_NODES),
            string_bytes: Cell::new(MAX_ITEM_STRING_BYTES),
        })
    }

    fn charge_node(&self) -> bool {
        match self.nodes.get().checked_sub(1) {
            Some(left) => {
                self.nodes.set(left);
                true
            }
            None => false,
        }
    }

    fn charge_string(&self, len: usize) -> bool {
        match self.string_bytes.get().checked_sub(len) {
            Some(left) => {
                self.string_bytes.set(left);
                true
            }
            None => false,
        }
    }
}

/// `DeserializeSeed` producing one budget-bounded `Value`.
struct BoundedSeed {
    budget: Rc<ItemBudget>,
}

impl<'de> DeserializeSeed<'de> for BoundedSeed {
    type Value = serde_json::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if !self.budget.charge_node() {
            IgnoredAny::deserialize(deserializer)?;
            return Ok(serde_json::Value::Null);
        }
        deserializer.deserialize_any(BoundedVisitor {
            budget: self.budget,
        })
    }
}

struct BoundedVisitor {
    budget: Rc<ItemBudget>,
}

impl BoundedVisitor {
    fn text(&self, text: &str) -> serde_json::Value {
        if self.budget.charge_string(text.len()) {
            serde_json::Value::String(text.to_owned())
        } else {
            serde_json::Value::Null
        }
    }
}

impl<'de> Visitor<'de> for BoundedVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value within the per-item budget")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::from(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::from(value))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::from(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(self.text(value))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(if self.budget.charge_string(value.len()) {
            serde_json::Value::String(value)
        } else {
            serde_json::Value::Null
        })
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_ITEM_ARRAY));
        loop {
            if items.len() >= MAX_ITEM_ARRAY {
                // Truncate: skip the tail without allocating it.
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                break;
            }
            match seq.next_element_seed(BoundedSeed {
                budget: Rc::clone(&self.budget),
            })? {
                Some(item) => items.push(item),
                None => break,
            }
        }
        Ok(serde_json::Value::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if entries.len() >= MAX_ITEM_MAP
                || key.len() > MAX_ITEM_KEY_BYTES
                || !self.budget.charge_string(key.len())
            {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let value = map.next_value_seed(BoundedSeed {
                budget: Rc::clone(&self.budget),
            })?;
            entries.insert(key, value);
        }
        Ok(serde_json::Value::Object(entries))
    }
}

/// Deserialize an array with per-item salvage: malformed items are
/// skipped (logged at debug, first few only) instead of failing the
/// whole response. A non-array value still fails. Exact duplicates
/// are dropped when `dedupe` (streams/subtitles: identical entries
/// are pure noise) and the result is truncated to `cap`.
///
/// The array is streamed (`SeqAccess`), never collected into a
/// `Vec<Value>` first: at most `examined_budget(cap)` items are
/// converted — each through a budget-bounded intermediate `Value`
/// (see [`MAX_ITEM_NODES`]) — and any tail past the retained cap or
/// the examined budget is skipped unconverted. This holds whether
/// the source is raw JSON bytes or an already-materialized `Value`
/// (the service's cache path), where it bounds conversion/cloning
/// work even though the tree already exists.
fn salvage_items<'de, D, T>(deserializer: D, cap: usize, dedupe: bool) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + PartialEq,
{
    struct SalvageVisitor<T> {
        cap: usize,
        dedupe: bool,
        marker: PhantomData<T>,
    }

    impl<'de, T> Visitor<'de> for SalvageVisitor<T>
    where
        T: serde::de::DeserializeOwned + PartialEq,
    {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of addon items")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let budget = examined_budget(self.cap);
            let mut out: Vec<T> = Vec::with_capacity(self.cap.min(128));
            let mut examined = 0usize;
            let mut malformed = 0usize;
            loop {
                if out.len() >= self.cap || examined >= budget {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    break;
                }
                let Some(item) = seq.next_element_seed(BoundedSeed {
                    budget: ItemBudget::new(),
                })?
                else {
                    break;
                };
                examined += 1;
                match T::deserialize(item) {
                    Ok(value) => {
                        if self.dedupe && out.contains(&value) {
                            continue;
                        }
                        out.push(value);
                    }
                    Err(e) => {
                        malformed += 1;
                        // Bound log/redaction work too: a hostile
                        // array must not mint thousands of log lines.
                        if malformed <= 8 {
                            tracing::debug!(
                                error = %crate::redact::redact_text(&e.to_string()),
                                "skipping malformed addon item"
                            );
                        }
                    }
                }
            }
            if malformed > 8 {
                tracing::debug!(
                    malformed,
                    examined,
                    "skipped malformed addon items (log capped)"
                );
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(SalvageVisitor {
        cap,
        dedupe,
        marker: PhantomData,
    })
}

macro_rules! salvage_fn {
    ($name:ident, $ty:ty, $cap:expr, $dedupe:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<Vec<$ty>, D::Error>
        where
            D: Deserializer<'de>,
        {
            salvage_items(deserializer, $cap, $dedupe)
        }
    };
}

salvage_fn!(salvage_metas, MetaPreview, MAX_CATALOG_METAS, false);
salvage_fn!(salvage_streams, Stream, MAX_STREAMS, true);
salvage_fn!(salvage_subtitles, Subtitle, MAX_SUBTITLES, true);
salvage_fn!(salvage_videos, Video, MAX_VIDEOS, false);
salvage_fn!(salvage_links, MetaLink, MAX_SUBTITLES, false);
salvage_fn!(salvage_catalogs, CatalogDef, MAX_MANIFEST_CATALOGS, false);
salvage_fn!(
    salvage_resources,
    ResourceRef,
    MAX_MANIFEST_RESOURCES,
    false
);
salvage_fn!(salvage_extras, CatalogExtraDef, MAX_SUBTITLES, false);
salvage_fn!(salvage_config, ConfigField, MAX_SUBTITLES, false);
salvage_fn!(
    salvage_addon_catalogs,
    AddonCatalogDef,
    MAX_MANIFEST_CATALOGS,
    false
);

/// One array element as `Some(string)` or skipped `None`, consuming
/// non-string elements (including nested arrays/objects) without
/// materializing them, so a string list can be streamed.
struct StringOrSkip(Option<String>);

impl<'de> Deserialize<'de> for StringOrSkip {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SkipVisitor;
        impl<'de> Visitor<'de> for SkipVisitor {
            type Value = StringOrSkip;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StringOrSkip(Some(value.to_owned())))
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(StringOrSkip(Some(value)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(StringOrSkip(None))
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(StringOrSkip(None))
            }
        }
        deserializer.deserialize_any(SkipVisitor)
    }
}

/// Extract the label from one `{name}` object entry (D-6: addons
/// send TMDB-style `{"id":28,"name":"Action"}` genres/cast instead
/// of plain strings). Streamed: only the first string `name` is
/// retained, every other value is skipped unmaterialized, and the
/// scan is bounded to [`MAX_ITEM_MAP`] entries — a `name` buried
/// past that in junk keys is dropped rather than forcing a scan of
/// the whole object. The tail is still consumed so the stream
/// stays in sync. A non-string or nested-object `name` is no label.
fn collect_name_from_map<'de, A>(mut map: A) -> Result<Option<String>, A::Error>
where
    A: MapAccess<'de>,
{
    let mut name: Option<String> = None;
    let mut examined = 0usize;
    while let Some(key) = map.next_key::<String>()? {
        examined += 1;
        if name.is_none() && examined <= MAX_ITEM_MAP && key == "name" {
            if let StringOrSkip(Some(text)) = map.next_value::<StringOrSkip>()? {
                name = Some(text);
            }
        } else {
            map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(name)
}

/// One string-list element: a plain string, or a `{name}` object
/// whose label is extracted by [`collect_name_from_map`]. Anything
/// else is skipped `None` without materializing it.
struct StringEntryOrSkip(Option<String>);

impl<'de> Deserialize<'de> for StringEntryOrSkip {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = StringEntryOrSkip;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a {name} object")
            }

            fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(Some(value.to_owned())))
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(Some(value)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StringEntryOrSkip(None))
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(StringEntryOrSkip(None))
            }
            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                collect_name_from_map(map).map(StringEntryOrSkip)
            }
        }
        deserializer.deserialize_any(EntryVisitor)
    }
}

/// Stream a string list from an array: string and `{name}`-object
/// entries are retained, at most `MAX_SUBTITLES` of them, and at
/// most `examined_budget(MAX_SUBTITLES)` elements are examined —
/// the tail is skipped unconverted (A3: previously the whole array
/// was materialized as `Value`s, then filtered and truncated).
fn collect_string_seq<'de, A>(mut seq: A) -> Result<Vec<String>, A::Error>
where
    A: SeqAccess<'de>,
{
    let budget = examined_budget(MAX_SUBTITLES);
    let mut out: Vec<String> = Vec::new();
    let mut examined = 0usize;
    loop {
        if out.len() >= MAX_SUBTITLES || examined >= budget {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            break;
        }
        match seq.next_element::<StringEntryOrSkip>()? {
            Some(StringEntryOrSkip(Some(text))) => {
                examined += 1;
                out.push(text);
            }
            Some(StringEntryOrSkip(None)) => examined += 1,
            None => break,
        }
    }
    Ok(out)
}

/// Visitor for the flexible string-list fields: an array streams
/// through [`collect_string_seq`]; a bare string (D-6:
/// `"genres":"Drama, Comedy"`) or bare `{name}` object is a
/// one-entry list; anything else is consumed and yields `None`
/// (the `Option` form) or an empty list.
struct StringVecVisitor;

impl<'de> Visitor<'de> for StringVecVisitor {
    type Value = Option<Vec<String>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of strings, a string, or a {name} object")
    }

    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        collect_string_seq(seq).map(Some)
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        Ok(collect_name_from_map(map)?.map(|name| vec![name]))
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(vec![value.to_owned()]))
    }
    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Some(vec![value]))
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

/// `Option<Vec<String>>` keeping string and `{name}`-object
/// entries, or a bare string/`{name}` object as a one-entry list;
/// anything else becomes `None` instead of failing the manifest.
/// Retained and examined counts are capped (see
/// [`collect_string_seq`]).
fn flexible_opt_string_vec<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(StringVecVisitor)
}

/// `Option<Vec<serde_json::Value>>` for config `options`: retained
/// and examined counts capped like the string lists, each option a
/// budget-bounded `Value`; a non-array becomes `None`. The retained
/// cap (512) stays above the validate-time options cap (256), so
/// A2 rejection still fires.
fn flexible_opt_value_vec<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<serde_json::Value>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ValueVecVisitor;
    impl<'de> Visitor<'de> for ValueVecVisitor {
        type Value = Option<Vec<serde_json::Value>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of config options")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let budget = examined_budget(MAX_SUBTITLES);
            let mut out = Vec::new();
            let mut examined = 0usize;
            loop {
                if out.len() >= MAX_SUBTITLES || examined >= budget {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    break;
                }
                match seq.next_element_seed(BoundedSeed {
                    budget: ItemBudget::new(),
                })? {
                    Some(value) => {
                        examined += 1;
                        out.push(value);
                    }
                    None => break,
                }
            }
            Ok(Some(out))
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }
    deserializer.deserialize_any(ValueVecVisitor)
}

/// Header map (`proxyHeaders` request/response): at most 128
/// retained string entries, at most 512 examined; non-string values
/// and non-map shapes degrade to absent entries / an empty map
/// instead of failing the stream's hints.
fn capped_string_map<'de, D>(deserializer: D) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct MapVisitor;
    impl<'de> Visitor<'de> for MapVisitor {
        type Value = HashMap<String, String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a header map")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = HashMap::new();
            let mut examined = 0usize;
            while let Some(key) = map.next_key::<String>()? {
                examined += 1;
                if examined > 512 || out.len() >= 128 || key.len() > MAX_ITEM_KEY_BYTES {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
                if let StringOrSkip(Some(value)) = map.next_value::<StringOrSkip>()? {
                    out.insert(key, value);
                }
            }
            Ok(out)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(HashMap::new())
        }

        fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
    }
    deserializer.deserialize_any(MapVisitor)
}

/// `Option<u64>` from a number, a numeric string, or a float; negative,
/// non-finite, or unparseable values become `None` instead of failing
/// the whole response (cache hints, `videoSize`, `fileIdx`).
fn flexible_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        }),
        Some(serde_json::Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    })
}

/// `Option<u32>` with the same tolerance as [`flexible_u64`].
fn flexible_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(flexible_u64(deserializer)?.and_then(|n| u32::try_from(n).ok()))
}

/// Bool from a bool, `"true"`/`"false"`, or a number (non-zero).
/// Anything else is `false`; a wrong-typed hint never kills its item.
fn flexible_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::String(text)) => {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            )
        }
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    })
}

/// `Option<bool>` with the same tolerance as [`flexible_bool`], but
/// absent/unrecognized stays `None`.
fn flexible_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Bool(b)) => Some(b),
        Some(serde_json::Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        Some(serde_json::Value::Number(n)) => n.as_f64().map(|f| f != 0.0),
        _ => None,
    })
}

/// String list keeping string and `{name}`-object entries
/// (numbers/null/nameless objects in `genres`/`cast`/… are dropped,
/// not fatal); a bare string or bare `{name}` object is a
/// one-entry list (D-6 upstream forms), anything else is empty.
/// Streamed with retained/examined caps (see [`collect_string_seq`]).
fn flexible_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(deserializer
        .deserialize_any(StringVecVisitor)?
        .unwrap_or_default())
}

/// A nested hints object that degrades to `Default` when malformed
/// instead of failing its parent item.
fn salvage_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|v| T::deserialize(v).ok())
        .unwrap_or_default())
}

/// A nested optional object that degrades to `None` when malformed.
fn salvage_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| T::deserialize(v).ok()))
}

/// Required string that also accepts a JSON number (`"id": 7`).
fn flexible_required_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    match flexible_string(deserializer)? {
        Some(text) => Ok(text),
        None => Err(serde::de::Error::custom("expected a string")),
    }
}

/// An addon manifest, served at `GET /manifest.json`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(deserialize_with = "salvage_resources")]
    pub resources: Vec<ResourceRef>,
    #[serde(deserialize_with = "flexible_string_vec")]
    pub types: Vec<String>,
    #[serde(default, deserialize_with = "salvage_catalogs")]
    pub catalogs: Vec<CatalogDef>,
    /// ID prefixes this addon answers for (e.g. `["tt"]`). Does not apply
    /// to catalog requests.
    #[serde(
        default,
        deserialize_with = "flexible_opt_string_vec",
        skip_serializing_if = "Option::is_none"
    )]
    pub id_prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_email: Option<String>,
    #[serde(default, deserialize_with = "salvage_or_default")]
    pub behavior_hints: BehaviorHints,
    /// User-configuration fields the addon declares for its configure
    /// page. Retained (not yet acted on) so a future permissions/config
    /// screen derived from this type cannot silently omit them.
    #[serde(
        default,
        deserialize_with = "salvage_config",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub config: Vec<ConfigField>,
    /// Catalogs of *other* addons' manifests this addon declares.
    /// Retained for the same reason as `config`.
    #[serde(
        default,
        deserialize_with = "salvage_addon_catalogs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub addon_catalogs: Vec<AddonCatalogDef>,
    /// Top-level `epgProvider`, if an addon declares it here rather than
    /// under `behaviorHints` (where the protocol documents it; see
    /// [`BehaviorHints::epg_provider`]). Shape is not yet modelled, so
    /// the raw value is retained verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_provider: Option<serde_json::Value>,
}

/// One entry of a manifest `config` array: a field on the addon's
/// configure page. Known subfields are typed; anything else is retained
/// in `extra` so parse/serialize round-trips losslessly. Every field is
/// optional/defaulted — a malformed config entry must not make an
/// otherwise valid manifest uninstallable.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigField {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// `text`, `number`, `password`, `checkbox`, or `select`.
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Default value; type depends on `kind`, so kept as raw JSON.
    #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "flexible_opt_value_vec",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Unknown subfields, preserved verbatim.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// One entry of a manifest `addonCatalogs` array. Same retention rules
/// as [`ConfigField`]: known subfields typed, the rest kept in `extra`.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonCatalogDef {
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unknown subfields, preserved verbatim.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Manifest {
    /// Whether this addon declares `resource` for content `kind` and,
    /// when prefixes are declared, for an ID starting with one of them.
    /// Catalogs ignore ID prefixes per the protocol.
    pub fn supports(&self, resource: &str, kind: &str, id: Option<&str>) -> bool {
        self.resources.iter().any(|r| {
            if r.name() != resource {
                return false;
            }
            let types = r.types().unwrap_or(&self.types);
            if !types.iter().any(|t| t == kind) {
                return false;
            }
            if resource == "catalog" {
                return true;
            }
            // Protocol: the string form inherits the manifest-level
            // prefixes, but the object form without `idPrefixes`
            // matches ALL ids — it does not inherit. The two `None`s
            // mean opposite things, so match on the variant.
            let prefixes = match r {
                ResourceRef::Simple(_) => self.id_prefixes.as_deref(),
                ResourceRef::Detailed { id_prefixes, .. } => id_prefixes.as_deref(),
            }
            // An empty `idPrefixes: []` means all IDs, like an absent
            // list (stremio-core treats empty as all-supported), not
            // no IDs.
            .filter(|prefixes| !prefixes.is_empty());
            match (prefixes, id) {
                (None, _) | (_, None) => true,
                (Some(prefixes), Some(id)) => prefixes.iter().any(|p| id.starts_with(p.as_str())),
            }
        })
    }

    /// Copy safe to persist at rest (F6). The raw manifest JSON an
    /// addon serves must never be stored verbatim: unknown top-level
    /// fields and secret-shaped values (a `config` default for a
    /// password field, unknown subfields retained in `extra`, the
    /// unmodelled top-level `epgProvider` value) would otherwise sit
    /// in the database indefinitely, readable by anything that can
    /// read the DB file or a backup of it.
    ///
    /// Stripped here: every `config[].default`, every unknown
    /// subfield retained in `config[].extra` /
    /// `addonCatalogs[].extra`, and the raw top-level `epgProvider`
    /// value (the modelled `behaviorHints.epgProvider` bool is
    /// kept). Unknown top-level fields never survive parsing into
    /// this type in the first place. Everything consent, planning,
    /// and display actually use — identity, resources, types,
    /// catalogs, hints, config keys/kinds/titles/options/required,
    /// addon-catalog identity — is preserved, so a sanitized
    /// manifest validates, fingerprints, and diffs for consent
    /// escalation exactly like the fetched one (the fingerprint and
    /// escalation checks never read defaults/extras/`epgProvider`).
    pub fn sanitized_for_storage(&self) -> Self {
        let mut sanitized = self.clone();
        for field in &mut sanitized.config {
            field.default_value = None;
            field.extra.clear();
        }
        for catalog in &mut sanitized.addon_catalogs {
            catalog.extra.clear();
        }
        sanitized.epg_provider = None;
        sanitized
    }

    /// The only form in which a manifest may be persisted: the
    /// parsed manifest, sanitized by [`Self::sanitized_for_storage`]
    /// and re-serialized. Never persist the raw response body.
    pub fn to_storage_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.sanitized_for_storage())
    }

    /// Read a persisted manifest back, sanitizing on the way in so
    /// legacy rows written before F6 (raw JSON stored verbatim,
    /// secret-shaped fields included) are safe the moment they are
    /// read: defaults/extras/`epgProvider` are dropped in memory
    /// and never reach planning, display, or logs, even though the
    /// legacy bytes may still be at rest until the row is next
    /// written. Callers that can write should scrub such rows by
    /// re-storing [`Self::to_storage_json`] (see the service-layer
    /// spec); a row that does not parse at all yields `Err` and
    /// must be treated as no manifest, never surfaced raw.
    pub fn from_storage_json(json: &str) -> Result<Self, serde_json::Error> {
        let manifest: Self = serde_json::from_str(json)?;
        Ok(manifest.sanitized_for_storage())
    }
}

/// A manifest `resources` entry: either a bare name (`"stream"`, inheriting
/// the manifest-level `types`/`idPrefixes`) or an object with per-resource
/// filtering.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResourceRef {
    Simple(String),
    Detailed {
        name: String,
        #[serde(
            default,
            deserialize_with = "flexible_opt_string_vec",
            skip_serializing_if = "Option::is_none"
        )]
        types: Option<Vec<String>>,
        #[serde(
            default,
            rename = "idPrefixes",
            deserialize_with = "flexible_opt_string_vec",
            skip_serializing_if = "Option::is_none"
        )]
        id_prefixes: Option<Vec<String>>,
    },
}

impl ResourceRef {
    pub fn name(&self) -> &str {
        match self {
            Self::Simple(name) | Self::Detailed { name, .. } => name,
        }
    }

    /// Per-resource types, or `None` to inherit the manifest-level list.
    pub fn types(&self) -> Option<&[String]> {
        match self {
            Self::Simple(_) => None,
            Self::Detailed { types, .. } => types.as_deref(),
        }
    }

    /// Per-resource ID prefixes as declared. `None` means opposite
    /// things per variant: string form inherits the manifest-level
    /// list, object form without `idPrefixes` matches all IDs. Callers
    /// deciding support must match on the variant (see
    /// [`Manifest::supports`]), not just this accessor.
    pub fn id_prefixes(&self) -> Option<&[String]> {
        match self {
            Self::Simple(_) => None,
            Self::Detailed { id_prefixes, .. } => id_prefixes.as_deref(),
        }
    }
}

/// A catalog declared in the manifest: `GET /catalog/{type}/{id}.json`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogDef {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    /// Optional in the protocol: the minimal examples omit it. Empty
    /// when absent; use [`CatalogDef::display_name`] for UI text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(
        default,
        deserialize_with = "salvage_extras",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub extra: Vec<CatalogExtraDef>,
}

impl CatalogDef {
    /// Name to show in the UI: the declared `name`, or the catalog `id`
    /// when the addon omitted it (or sent only whitespace).
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    pub fn supports_extra(&self, name: &str) -> bool {
        self.extra.iter().any(|e| e.name == name)
    }

    /// Search-only catalogs declare `search` as a required extra.
    pub fn requires_search(&self) -> bool {
        self.extra
            .iter()
            .any(|e| e.name == "search" && e.is_required)
    }
}

/// One supported catalog extra argument (`search`, `genre`, `skip`, …).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogExtraDef {
    pub name: String,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub is_required: bool,
    #[serde(
        default,
        deserialize_with = "flexible_opt_string_vec",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "flexible_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub options_limit: Option<u32>,
}

/// Manifest-level `behaviorHints`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BehaviorHints {
    #[serde(default, deserialize_with = "flexible_bool")]
    pub configurable: bool,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub configuration_required: bool,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub adult: bool,
    /// Addon exposes the user's IP to peers; the UI must warn before use.
    #[serde(default, deserialize_with = "flexible_bool")]
    pub p2p: bool,
    /// Addon provides EPG (TV guide) data for `tv` catalogs. Retained
    /// so permission derivation cannot omit it; not yet acted on.
    #[serde(
        default,
        deserialize_with = "flexible_bool",
        skip_serializing_if = "is_false"
    )]
    pub epg_provider: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Short-form metadata as returned inside catalogs.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaPreview {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    /// `poster`, `square`, or `landscape`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_shape: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_info: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub imdb_rating: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub genres: Vec<String>,
    /// Legacy singular `genre` (string or string array; TMDB and
    /// YouTube-channel addons send it alongside/without `genres`).
    /// Retained so the mapping layer can union it instead of
    /// yielding a genre-less item (M-5).
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub genre: Vec<String>,
    /// Other names, in the order the catalog gives them.
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub aliases: Vec<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub original_title: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub popularity: Option<String>,
    /// The same measure from several sources, by source name.
    #[serde(
        default,
        deserialize_with = "salvage_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub popularities: Option<std::collections::HashMap<String, f64>>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub vote_count: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub released: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub language: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub country: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub awards: Option<String>,
}

/// Full metadata from `GET /meta/{type}/{id}.json`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaDetail {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_shape: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_info: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub imdb_rating: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub genres: Vec<String>,
    /// Legacy singular `genre`; see [`MetaPreview::genre`].
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub genre: Vec<String>,
    /// Other names, in the order the catalog gives them.
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub aliases: Vec<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub original_title: Option<String>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub popularity: Option<String>,
    /// The same measure from several sources, by source name.
    #[serde(
        default,
        deserialize_with = "salvage_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub popularities: Option<std::collections::HashMap<String, f64>>,
    #[serde(
        default,
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub vote_count: Option<String>,
    /// ISO 8601 release timestamp, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awards: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cast: Vec<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub director: Vec<String>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub writer: Vec<String>,
    #[serde(
        default,
        deserialize_with = "salvage_links",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub links: Vec<MetaLink>,
    /// Episodes/programmes. Empty for movies, whose single video ID equals
    /// the meta ID.
    #[serde(
        default,
        deserialize_with = "salvage_videos",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub videos: Vec<Video>,
    #[serde(
        default,
        deserialize_with = "salvage_or_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    #[serde(rename = "trailerStreams")]
    pub trailer_streams: Vec<Stream>,
    #[serde(default, deserialize_with = "salvage_or_default")]
    pub behavior_hints: MetaBehaviorHints,
}

impl MetaDetail {
    /// Project down to the catalog preview shape.
    pub fn preview(&self) -> MetaPreview {
        MetaPreview {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            poster: self.poster.clone(),
            poster_shape: self.poster_shape.clone(),
            background: self.background.clone(),
            logo: self.logo.clone(),
            description: self.description.clone(),
            release_info: self.release_info.clone(),
            imdb_rating: self.imdb_rating.clone(),
            genres: self.genres.clone(),
            genre: self.genre.clone(),
            aliases: self.aliases.clone(),
            original_title: self.original_title.clone(),
            popularity: self.popularity.clone(),
            popularities: self.popularities.clone(),
            vote_count: self.vote_count.clone(),
            released: self.released.clone(),
            language: self.language.clone(),
            country: self.country.clone(),
            awards: self.awards.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaLink {
    pub name: String,
    pub category: String,
    pub url: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaBehaviorHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_video_id: Option<String>,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub is_live: bool,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub has_scheduled_videos: bool,
}

/// One episode/programme inside [`MetaDetail::videos`]. Episode IDs follow
/// `{metaId}:{season}:{episode}` (e.g. `tt0108778:1:1`).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Video {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    /// Per-video runtime string (`"24 min"`); parsed by the
    /// mapping layer, never guessed here.
    #[serde(
        default,
        deserialize_with = "flexible_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub season: Option<u32>,
    #[serde(
        default,
        deserialize_with = "flexible_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub episode: Option<u32>,
    #[serde(
        default,
        deserialize_with = "flexible_opt_bool",
        skip_serializing_if = "Option::is_none"
    )]
    pub available: Option<bool>,
    /// Exclusive streams: when present, the client must not ask other
    /// addons for streams for this video.
    #[serde(
        default,
        deserialize_with = "salvage_streams",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub streams: Vec<Stream>,
}

/// One stream source. Exactly one source field is expected to be set;
/// see [`crate::classify_stream`] for how Chez Haruo treats each kind.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_idx: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "salvage_subtitles",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub subtitles: Vec<Subtitle>,
    #[serde(default, deserialize_with = "salvage_or_default")]
    pub behavior_hints: StreamBehaviorHints,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub sources: Vec<String>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamBehaviorHints {
    /// Streams sharing a binge group may be auto-selected for the next
    /// episode under the user's binge policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binge_group: Option<String>,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub not_web_ready: bool,
    #[serde(
        default,
        deserialize_with = "salvage_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub proxy_headers: Option<ProxyHeaders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "flexible_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub video_size: Option<u64>,
    #[serde(
        default,
        deserialize_with = "flexible_string_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub country_whitelist: Vec<String>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyHeaders {
    #[serde(
        default,
        deserialize_with = "capped_string_map",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub request: HashMap<String, String>,
    #[serde(
        default,
        deserialize_with = "capped_string_map",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub response: HashMap<String, String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subtitle {
    #[serde(deserialize_with = "flexible_required_string")]
    pub id: String,
    pub url: String,
    /// ISO 639-2 language code preferred by the protocol. Defaulted:
    /// a missing lang must not drop an otherwise usable subtitle.
    #[serde(default)]
    pub lang: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Addon-declared subtitle text encoding, verbatim (Team 13b).
    /// OpenSubtitles-v3-shaped addons send `SubEncoding`
    /// (`UTF-8`, `CP1256`, `Unknown|0`, …); it is authoritative
    /// over byte/language guessing downstream, so it is carried
    /// through instead of dropped. Wrong-typed values degrade to
    /// `None`, never drop the subtitle.
    #[serde(
        default,
        rename = "SubEncoding",
        alias = "subEncoding",
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub encoding: Option<String>,
    /// Authored frame rate × 1000 (`fpsMilli`: 23976 = 23.976 fps),
    /// for sync-drift presets. Range validation happens where it
    /// is consumed (metadata), not here.
    #[serde(
        default,
        rename = "fpsMilli",
        deserialize_with = "flexible_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub fps_milli: Option<u32>,
    /// Release the subtitle was authored for
    /// (`movieReleaseName`); kind markers (SDH/forced) and
    /// release matching read it when `label` is absent — live
    /// OpenSubtitles v3 sends no label at all (Team 13).
    #[serde(
        default,
        rename = "movieReleaseName",
        alias = "releaseName",
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_name: Option<String>,
    /// The subtitle file's own name (`subtitleFileName`), the
    /// most common carrier of `.SDH.` / `.forced.` markers.
    #[serde(
        default,
        rename = "subtitleFileName",
        deserialize_with = "tolerant_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub subtitle_file_name: Option<String>,
}

/// Cache hints addons may attach to any resource response (seconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheHints {
    #[serde(
        default,
        deserialize_with = "flexible_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_max_age: Option<u64>,
    #[serde(
        default,
        deserialize_with = "flexible_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub stale_revalidate: Option<u64>,
    #[serde(
        default,
        deserialize_with = "flexible_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub stale_error: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogResponse {
    #[serde(deserialize_with = "salvage_metas")]
    pub metas: Vec<MetaPreview>,
    #[serde(flatten)]
    pub cache: CacheHints,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaResponse {
    pub meta: MetaDetail,
    #[serde(flatten)]
    pub cache: CacheHints,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamResponse {
    #[serde(deserialize_with = "salvage_streams")]
    pub streams: Vec<Stream>,
    #[serde(flatten)]
    pub cache: CacheHints,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitlesResponse {
    #[serde(deserialize_with = "salvage_subtitles")]
    pub subtitles: Vec<Subtitle>,
    #[serde(flatten)]
    pub cache: CacheHints,
}

// Manual redacted `Debug` (S4): addon-controlled strings may carry
// config tokens / signed URLs / header credentials, so derived
// Debug must never print them raw. `Serialize` stays the data/cache
// path (round-trip), never a display path — do not log serialized
// forms of these types either.
fn dbg_text(value: &str) -> String {
    crate::redact::redact_text(value)
}
fn dbg_opt_text(value: &Option<String>) -> Option<String> {
    value.as_deref().map(dbg_text)
}
fn dbg_opt_url(value: &Option<String>) -> Option<String> {
    value.as_deref().map(crate::redact::redact_url)
}
fn dbg_texts(values: &[String]) -> Vec<String> {
    values.iter().map(|v| dbg_text(v)).collect()
}

impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("id", &dbg_text(&self.id))
            .field("version", &dbg_text(&self.version))
            .field("name", &dbg_text(&self.name))
            .field("description", &dbg_opt_text(&self.description))
            .field("resources", &self.resources)
            .field("types", &dbg_texts(&self.types))
            .field("catalogs", &self.catalogs)
            .field("id_prefixes", &self.id_prefixes.as_deref().map(dbg_texts))
            .field("background", &dbg_opt_url(&self.background))
            .field("logo", &dbg_opt_url(&self.logo))
            .field("contact_email", &dbg_opt_text(&self.contact_email))
            .field("behavior_hints", &self.behavior_hints)
            .field("config", &self.config)
            .field("addon_catalogs", &self.addon_catalogs)
            .field("epg_provider_present", &self.epg_provider.is_some())
            .finish()
    }
}

impl fmt::Debug for ConfigField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigField")
            .field("key", &dbg_text(&self.key))
            .field("kind", &dbg_text(&self.kind))
            .field("title", &dbg_opt_text(&self.title))
            // A default may be a credential; presence only.
            .field("default_present", &self.default_value.is_some())
            .field("options", &self.options.as_ref().map(|o| o.len()))
            .field("required", &self.required)
            .field("extra_entries", &self.extra.len())
            .finish()
    }
}

impl fmt::Debug for AddonCatalogDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddonCatalogDef")
            .field("kind", &dbg_text(&self.kind))
            .field("id", &dbg_text(&self.id))
            .field("name", &dbg_opt_text(&self.name))
            .field("extra_entries", &self.extra.len())
            .finish()
    }
}

impl fmt::Debug for ResourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Simple(name) => f.debug_tuple("Simple").field(&dbg_text(name)).finish(),
            Self::Detailed {
                name,
                types,
                id_prefixes,
            } => f
                .debug_struct("Detailed")
                .field("name", &dbg_text(name))
                .field("types", &types.as_deref().map(dbg_texts))
                .field("id_prefixes", &id_prefixes.as_deref().map(dbg_texts))
                .finish(),
        }
    }
}

impl fmt::Debug for CatalogDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogDef")
            .field("kind", &dbg_text(&self.kind))
            .field("id", &dbg_text(&self.id))
            .field("name", &dbg_text(&self.name))
            .field("extra", &self.extra)
            .finish()
    }
}

impl fmt::Debug for CatalogExtraDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogExtraDef")
            .field("name", &dbg_text(&self.name))
            .field("is_required", &self.is_required)
            .field("options", &self.options.as_deref().map(dbg_texts))
            .field("options_limit", &self.options_limit)
            .finish()
    }
}

impl fmt::Debug for MetaPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaPreview")
            .field("id", &dbg_text(&self.id))
            .field("kind", &dbg_text(&self.kind))
            .field("name", &dbg_text(&self.name))
            .field("poster", &dbg_opt_url(&self.poster))
            .field("poster_shape", &dbg_opt_text(&self.poster_shape))
            .field("background", &dbg_opt_url(&self.background))
            .field("logo", &dbg_opt_url(&self.logo))
            .field("description", &dbg_opt_text(&self.description))
            .field("release_info", &dbg_opt_text(&self.release_info))
            .field("imdb_rating", &dbg_opt_text(&self.imdb_rating))
            .field("genres", &dbg_texts(&self.genres))
            .field("genre", &dbg_texts(&self.genre))
            .finish()
    }
}

impl fmt::Debug for MetaDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaDetail")
            .field("id", &dbg_text(&self.id))
            .field("kind", &dbg_text(&self.kind))
            .field("name", &dbg_text(&self.name))
            .field("poster", &dbg_opt_url(&self.poster))
            .field("poster_shape", &dbg_opt_text(&self.poster_shape))
            .field("background", &dbg_opt_url(&self.background))
            .field("logo", &dbg_opt_url(&self.logo))
            .field("description", &dbg_opt_text(&self.description))
            .field("release_info", &dbg_opt_text(&self.release_info))
            .field("imdb_rating", &dbg_opt_text(&self.imdb_rating))
            .field("genres", &dbg_texts(&self.genres))
            .field("genre", &dbg_texts(&self.genre))
            .field("released", &dbg_opt_text(&self.released))
            .field("runtime", &dbg_opt_text(&self.runtime))
            .field("language", &dbg_opt_text(&self.language))
            .field("country", &dbg_opt_text(&self.country))
            .field("awards", &dbg_opt_text(&self.awards))
            .field("website", &dbg_opt_url(&self.website))
            .field("cast", &dbg_texts(&self.cast))
            .field("director", &dbg_texts(&self.director))
            .field("writer", &dbg_texts(&self.writer))
            .field("links", &self.links)
            .field("videos", &self.videos)
            .field("behavior_hints", &self.behavior_hints)
            .finish()
    }
}

impl fmt::Debug for MetaLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaLink")
            .field("name", &dbg_text(&self.name))
            .field("category", &dbg_text(&self.category))
            .field("url", &crate::redact::redact_url(&self.url))
            .finish()
    }
}

impl fmt::Debug for MetaBehaviorHints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaBehaviorHints")
            .field("default_video_id", &dbg_opt_text(&self.default_video_id))
            .field("is_live", &self.is_live)
            .field("has_scheduled_videos", &self.has_scheduled_videos)
            .finish()
    }
}

impl fmt::Debug for Video {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Video")
            .field("id", &dbg_text(&self.id))
            .field("title", &dbg_text(&self.title))
            .field("released", &dbg_opt_text(&self.released))
            .field("thumbnail", &dbg_opt_url(&self.thumbnail))
            .field("overview", &dbg_opt_text(&self.overview))
            .field("runtime", &dbg_opt_text(&self.runtime))
            .field("season", &self.season)
            .field("episode", &self.episode)
            .field("available", &self.available)
            .field("streams", &self.streams)
            .finish()
    }
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("url", &dbg_opt_url(&self.url))
            .field("yt_id", &dbg_opt_text(&self.yt_id))
            .field("info_hash", &dbg_opt_text(&self.info_hash))
            .field("file_idx", &self.file_idx)
            .field("external_url", &dbg_opt_url(&self.external_url))
            .field("name", &dbg_opt_text(&self.name))
            .field("title", &dbg_opt_text(&self.title))
            .field("description", &dbg_opt_text(&self.description))
            .field("subtitles", &self.subtitles)
            .field("behavior_hints", &self.behavior_hints)
            .finish()
    }
}

impl fmt::Debug for StreamBehaviorHints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamBehaviorHints")
            .field("binge_group", &dbg_opt_text(&self.binge_group))
            .field("not_web_ready", &self.not_web_ready)
            .field("proxy_headers", &self.proxy_headers)
            .field("filename", &dbg_opt_text(&self.filename))
            .field("video_hash", &dbg_opt_text(&self.video_hash))
            .field("video_size", &self.video_size)
            .field("country_whitelist", &dbg_texts(&self.country_whitelist))
            .finish()
    }
}

impl fmt::Debug for ProxyHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Header values may be Cookie/Authorization credentials:
        // names (redacted) and counts only, never values.
        let mut request_names: Vec<String> = self.request.keys().map(|k| dbg_text(k)).collect();
        request_names.sort();
        let mut response_names: Vec<String> = self.response.keys().map(|k| dbg_text(k)).collect();
        response_names.sort();
        f.debug_struct("ProxyHeaders")
            .field("request_names", &request_names)
            .field("response_names", &response_names)
            .finish()
    }
}

impl fmt::Debug for Subtitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subtitle")
            .field("id", &dbg_text(&self.id))
            .field("url", &crate::redact::redact_url(&self.url))
            .field("lang", &dbg_text(&self.lang))
            .field("label", &dbg_opt_text(&self.label))
            .field("encoding", &dbg_opt_text(&self.encoding))
            .field("fps_milli", &self.fps_milli)
            .field("release_name", &dbg_opt_text(&self.release_name))
            .field(
                "subtitle_file_name",
                &dbg_opt_text(&self.subtitle_file_name),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_response_salvages_malformed_items_and_dedupes() {
        let resp: StreamResponse = serde_json::from_str(
            r#"{"streams":[
                {"url":"https://cdn.example.org/a.mkv","name":"A"},
                {"url":123,"name":"wrong-typed url"},
                "not an object",
                null,
                {"url":"https://cdn.example.org/a.mkv","name":"A"},
                {"externalUrl":"https://service.example.org/watch/1",
                 "behaviorHints":{"notWebReady":"true","videoSize":"1048576"},
                 "subtitles":[{"id":7,"url":"https://cdn.example.org/en.srt","lang":"eng"},
                              {"id":"x"}]}
            ],"cacheMaxAge":"60"}"#,
        )
        .expect("one malformed stream must not fail the whole response");
        assert_eq!(resp.streams.len(), 2, "salvaged + exact-duplicate removed");
        assert_eq!(resp.cache.cache_max_age, Some(60));
        let hints = &resp.streams[1].behavior_hints;
        assert!(hints.not_web_ready);
        assert_eq!(hints.video_size, Some(1_048_576));
        assert_eq!(resp.streams[1].subtitles.len(), 1);
        assert_eq!(resp.streams[1].subtitles[0].id, "7");
        assert!(serde_json::from_str::<StreamResponse>(r#"{"streams":{}}"#).is_err());
        assert!(serde_json::from_str::<StreamResponse>(r#"{}"#).is_err());
    }

    #[test]
    fn subtitles_response_salvages_and_caps() {
        let resp: SubtitlesResponse = serde_json::from_str(
            r#"{"subtitles":[
                {"id":"1","url":"https://cdn.example.org/en.srt","lang":"eng"},
                {"url":"https://cdn.example.org/no-id.srt"},
                {"id":"2","url":42,"lang":"spa"},
                {"id":"3","url":"https://cdn.example.org/fr.srt"}
            ],"cacheMaxAge":-5,"staleRevalidate":1.9}"#,
        )
        .expect("malformed subtitle items are salvaged");
        let ids: Vec<&str> = resp.subtitles.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["1", "3"]);
        assert_eq!(
            resp.cache.cache_max_age, None,
            "negative hint dropped, not fatal"
        );
        assert_eq!(resp.cache.stale_revalidate, Some(1));

        // Item cap: a 4 MiB body can carry ~100k tiny streams; the
        // response is truncated to a bounded count, first items kept.
        let many = format!(
            "{{\"streams\":[{}]}}",
            (0..2000)
                .map(|i| format!("{{\"url\":\"https://cdn.example.org/{i}.mkv\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let resp: StreamResponse = serde_json::from_str(&many).unwrap();
        assert!(
            resp.streams.len() <= 512,
            "capped, got {}",
            resp.streams.len()
        );
        assert_eq!(
            resp.streams[0].url.as_deref(),
            Some("https://cdn.example.org/0.mkv")
        );
    }

    #[test]
    fn subtitles_keep_opensubtitles_v3_fields() {
        // Team 13b: live OpenSubtitles-v3-shaped entries (keys
        // observed 2026-12-28, no body downloaded) carry no
        // `label`; the encoding/fps/release fields are the data.
        // They must parse, round-trip under their wire names, and
        // degrade per-field when wrong-typed.
        let resp: SubtitlesResponse = serde_json::from_str(
            r#"{"subtitles":[
                {"id":"195","url":"https://subs.example.org/ar","lang":"ara",
                 "SubEncoding":"CP1256","fpsMilli":23976,"g":"195","m":123,
                 "season":1,"episode":1,
                 "movieReleaseName":"Show.S01E01.1080p.WEB.H264-GRP",
                 "subtitleFileName":"Show.S01E01.ar.SDH.srt",
                 "releaseFormat":"WEB","releaseGroup":"GRP"},
                {"id":"196","url":"https://subs.example.org/en","lang":"eng",
                 "SubEncoding":"Unknown|0","fpsMilli":"25000"},
                {"id":"197","url":"https://subs.example.org/es","lang":"es-419",
                 "SubEncoding":{"bad":true},"fpsMilli":-1,
                 "movieReleaseName":42}
            ],"cacheMaxAge":604800}"#,
        )
        .expect("OpenSubtitles-v3-shaped subtitles parse");
        assert_eq!(resp.subtitles.len(), 3);
        let ar = &resp.subtitles[0];
        assert_eq!(ar.label, None);
        assert_eq!(ar.encoding.as_deref(), Some("CP1256"));
        assert_eq!(ar.fps_milli, Some(23976));
        assert_eq!(
            ar.release_name.as_deref(),
            Some("Show.S01E01.1080p.WEB.H264-GRP")
        );
        assert_eq!(
            ar.subtitle_file_name.as_deref(),
            Some("Show.S01E01.ar.SDH.srt")
        );
        assert_eq!(resp.subtitles[1].encoding.as_deref(), Some("Unknown|0"));
        assert_eq!(resp.subtitles[1].fps_milli, Some(25000), "string fps");
        let es = &resp.subtitles[2];
        assert_eq!(es.encoding, None, "wrong-typed encoding degrades");
        assert_eq!(es.fps_milli, None, "negative fps degrades");
        assert_eq!(es.release_name.as_deref(), Some("42"));
        // Round-trip keeps the wire spellings (cache path).
        let wire = serde_json::to_string(&resp.subtitles[0]).unwrap();
        for key in [
            "SubEncoding",
            "fpsMilli",
            "movieReleaseName",
            "subtitleFileName",
        ] {
            assert!(wire.contains(key), "{key} in {wire}");
        }
        let back: Subtitle = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, resp.subtitles[0]);
    }

    #[test]
    fn meta_detail_salvages_videos_links_and_string_lists() {
        let resp: MetaResponse = serde_json::from_str(
            r#"{"meta":{"id":"tt1","type":"series","name":"Show",
                "genres":["Drama",42,null,"Comedy"],
                "cast":["Actor One",{"name":"object form"}],
                "links":[{"name":"IMDb","category":"imdb","url":"https://example.org/tt1"},
                         {"name":"broken"}],
                "videos":[
                    {"id":"tt1:1:1","title":"Pilot","season":"1","episode":1.0,"available":"true"},
                    {"title":"missing id"},
                    {"id":"tt1:1:2","title":"Second","season":1,"episode":2}
                ],
                "behaviorHints":"not-an-object"}}"#,
        )
        .expect("malformed nested items must not fail the meta");
        assert_eq!(resp.meta.genres, ["Drama", "Comedy"]);
        assert_eq!(resp.meta.cast, ["Actor One", "object form"]);
        assert_eq!(resp.meta.links.len(), 1);
        assert_eq!(resp.meta.videos.len(), 2);
        assert_eq!(resp.meta.videos[0].season, Some(1));
        assert_eq!(resp.meta.videos[0].episode, Some(1));
        assert_eq!(resp.meta.videos[0].available, Some(true));
    }

    #[test]
    fn string_vec_accepts_bare_string_and_name_objects_d6() {
        // D-6 upstream forms: a bare string instead of an array
        // (`"genres":"Drama, Comedy"` — splitting is the metadata
        // layer's job, the label is retained whole here) and
        // `{name}` objects inside the array (TMDB-style
        // `{"id":28,"name":"Action"}`). Neither may yield `[]`.
        let resp: MetaResponse = serde_json::from_str(
            r#"{"meta":{"id":"tt1","type":"movie","name":"M",
                "genres":"Drama, Comedy",
                "cast":[{"id":1,"name":"Actor One"},"Actor Two",
                        {"name":42},{"title":"Nope"},{"name":{"name":"Nested"}},
                        {"name":"Actor Three","extra":{"nested":[1,2,3]}},
                        {"name":"First","name":"Second"}],
                "director":{"name":"Dir One"}}}"#,
        )
        .unwrap();
        assert_eq!(resp.meta.genres, ["Drama, Comedy"]);
        assert_eq!(
            resp.meta.cast,
            ["Actor One", "Actor Two", "Actor Three", "First"],
            "object form extracted, non-string/title/nested names dropped, first name wins"
        );
        assert_eq!(resp.meta.director, ["Dir One"], "bare {{name}} object");

        // Same forms through the catalog salvage path (meta buffered
        // as a bounded Value, then converted) and the manifest
        // Option form (bare string/object become `Some`, not absent).
        let resp: CatalogResponse = serde_json::from_str(
            r#"{"metas":[
                {"id":"tt1","type":"movie","name":"A","genres":[{"id":28,"name":"Action"}]},
                {"id":"tt2","type":"movie","name":"B","genres":"Comedy"},
                {"id":"tt3","type":"movie","name":"C","genres":{"name":"Drama"}},
                {"id":"tt4","type":"movie","name":"D","genres":{"id":28}}]}"#,
        )
        .unwrap();
        assert_eq!(resp.metas[0].genres, ["Action"]);
        assert_eq!(resp.metas[1].genres, ["Comedy"]);
        assert_eq!(resp.metas[2].genres, ["Drama"]);
        assert!(resp.metas[3].genres.is_empty(), "nameless object is empty");

        let m: Manifest = serde_json::from_str(
            r#"{"id":"org.example.x","version":"1","name":"X",
                "resources":[{"name":"stream","types":"movie","idPrefixes":"tt"}],
                "types":"movie",
                "catalogs":[{"type":"movie","id":"top","extra":[
                    {"name":"genre","options":[{"name":"Drama"},"Comedy"]},
                    {"name":"sort","options":"year"}]}]}"#,
        )
        .unwrap();
        assert_eq!(m.types, ["movie"]);
        assert_eq!(m.resources[0].types().unwrap(), ["movie"]);
        assert_eq!(m.resources[0].id_prefixes().unwrap(), ["tt"]);
        assert_eq!(
            m.catalogs[0].extra[0].options.as_deref().unwrap(),
            ["Drama", "Comedy"]
        );
        assert_eq!(m.catalogs[0].extra[1].options.as_deref().unwrap(), ["year"]);
    }

    #[test]
    fn string_vec_name_objects_stay_bounded_d6() {
        // Object entries count against the same retained/examined
        // caps as plain strings, and the `name` scan inside one
        // object is bounded: a `name` buried past the entry budget
        // is dropped, the tail is skipped, and later fields parse.
        let many = format!(
            "{{\"meta\":{{\"id\":\"tt1\",\"type\":\"movie\",\"name\":\"M\",\"genres\":[{}]}}}}",
            (0..5_000)
                .map(|i| format!("{{\"name\":\"g{i}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let resp: MetaResponse = serde_json::from_str(&many).unwrap();
        assert_eq!(resp.meta.genres.len(), MAX_SUBTITLES);
        assert_eq!(resp.meta.genres[0], "g0");

        let mut junk = String::from(r#"{"meta":{"id":"tt1","type":"movie","name":"M","genres":["#);
        for _ in 0..5_000 {
            junk.push_str(r#"{"title":"junk"},"#);
        }
        junk.push_str(r#"{"name":"Drama"}],"cast":["After"]}}"#);
        let resp: MetaResponse = serde_json::from_str(&junk).unwrap();
        assert!(
            resp.meta.genres.is_empty(),
            "object past the examined budget must not be reached: {:?}",
            resp.meta.genres
        );
        assert_eq!(resp.meta.cast, ["After"], "tail skipped, stream in sync");

        let buried = format!(
            "{{\"meta\":{{\"id\":\"tt1\",\"type\":\"movie\",\"name\":\"M\",\
             \"genres\":[{{{}}}]}}}}",
            (0..1_000)
                .map(|i| format!("\"k{i}\":{i}"))
                .chain([r#""name":"Drama""#.to_owned()])
                .collect::<Vec<_>>()
                .join(",")
        );
        let resp: MetaResponse = serde_json::from_str(&buried).unwrap();
        assert!(
            resp.meta.genres.is_empty(),
            "name past the per-object entry budget is dropped: {:?}",
            resp.meta.genres
        );
    }

    #[test]
    fn manifest_salvages_malformed_catalogs_resources_extras() {
        let m: Manifest = serde_json::from_str(
            r#"{"id":"org.example.chaos","version":"1.0.0","name":"Chaos",
                "resources":["catalog",{"name":"stream","types":["movie"]},42,{"types":[]}],
                "types":["movie",7],
                "catalogs":[
                    {"type":"movie","id":"top","extra":[{"name":"genre"}, {"options":[]}, "junk"]},
                    {"type":"movie"},
                    "junk"
                ],
                "behaviorHints":{"configurable":"true","adult":1}}"#,
        )
        .expect("malformed manifest entries are salvaged");
        assert_eq!(m.resources.len(), 2);
        assert_eq!(m.types, ["movie"]);
        assert_eq!(m.catalogs.len(), 1);
        assert_eq!(m.catalogs[0].extra.len(), 1);
        assert!(m.behavior_hints.configurable);
        assert!(m.behavior_hints.adult);
    }

    #[test]
    fn salvage_examined_budget_bounds_malformed_and_duplicate_work_a3() {
        // A3: retained caps alone let a hostile array force conversion
        // of every item (malformed items and exact duplicates never
        // trip the retained cap). Examination itself is budgeted:
        // valid items past the budget are not reached, and the tail
        // is skipped without conversion.
        let mut metas = String::from(r#"{"metas":["#);
        for _ in 0..5_000 {
            metas.push_str(r#"{"bogus":true},"#);
        }
        metas.push_str(r#"{"id":"tt1","type":"movie","name":"Late"}]}"#);
        let resp: CatalogResponse = serde_json::from_str(&metas).unwrap();
        assert!(
            resp.metas.is_empty(),
            "valid meta past the examined budget must not be reached, got {}",
            resp.metas.len()
        );

        // Duplicate streams: dedupe means the retained cap never
        // trips, so without an examined budget every duplicate is
        // converted and compared.
        let mut streams = String::from(r#"{"streams":["#);
        for _ in 0..3_000 {
            streams.push_str(r#"{"url":"https://cdn.example.org/a.mkv"},"#);
        }
        streams.push_str(r#"{"url":"https://cdn.example.org/b.mkv"}]}"#);
        let resp: StreamResponse = serde_json::from_str(&streams).unwrap();
        assert_eq!(
            resp.streams.len(),
            1,
            "distinct stream past budget unreached"
        );

        // Within budget, salvage semantics are unchanged: malformed
        // and duplicate items are skipped and later valid items kept.
        let mut streams = String::from(r#"{"streams":["#);
        for _ in 0..100 {
            streams.push_str(r#"{"url":"https://cdn.example.org/a.mkv"},"#);
        }
        streams.push_str(r#"{"url":"https://cdn.example.org/b.mkv"}]}"#);
        let resp: StreamResponse = serde_json::from_str(&streams).unwrap();
        assert_eq!(resp.streams.len(), 2);
    }

    #[test]
    fn string_vec_examined_budget_and_nested_array_truncation_a3() {
        // Non-string entries never trip the retained cap; examination
        // is budgeted the same way, and collection stops at the cap
        // instead of materializing the whole array first.
        let mut genres =
            String::from(r#"{"meta":{"id":"tt1","type":"movie","name":"M","genres":["#);
        for _ in 0..5_000 {
            genres.push_str("42,");
        }
        genres.push_str(r#""Drama"]}}"#);
        let resp: MetaResponse = serde_json::from_str(&genres).unwrap();
        assert!(
            resp.meta.genres.is_empty(),
            "string past the examined budget must not be reached: {:?}",
            resp.meta.genres
        );

        // One catalog meta carrying a huge nested array: the meta is
        // retained with its genres capped, without materializing a
        // Value tree for all 100k entries first.
        let mut catalog =
            String::from(r#"{"metas":[{"id":"tt1","type":"movie","name":"M","genres":["#);
        for i in 0..100_000 {
            catalog.push_str(&format!("\"g{i}\","));
        }
        catalog.push_str(r#""last"]}]}"#);
        let resp: CatalogResponse = serde_json::from_str(&catalog).unwrap();
        assert_eq!(resp.metas.len(), 1);
        assert_eq!(resp.metas[0].genres.len(), MAX_SUBTITLES);
        assert_eq!(resp.metas[0].genres[0], "g0");
    }

    #[test]
    fn salvage_huge_array_is_fast_a3() {
        // Perf guard (generous bound): 200k malformed metas must be
        // budget-skipped, not converted. Prints the measured time.
        let mut body = String::from(r#"{"metas":["#);
        for _ in 0..200_000 {
            body.push_str(r#"{"bogus":true},"#);
        }
        body.push_str(r#"{"id":"tt1","type":"movie","name":"Late"}]}"#);
        let start = std::time::Instant::now();
        let resp: CatalogResponse = serde_json::from_str(&body).unwrap();
        let elapsed = start.elapsed();
        eprintln!("A3 200k malformed metas parsed in {elapsed:?}");
        assert!(resp.metas.is_empty());
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "budget-skipped parse took {elapsed:?}"
        );
    }

    #[test]
    fn salvage_budget_holds_from_value_and_keeps_trailing_fields_a3() {
        // The service also deserializes typed responses from an
        // already-materialized `Value` (cache path); conversion work
        // is budgeted there too, and fields after the array (cache
        // hints) still parse after a budget-skipped tail.
        let mut streams = String::from(r#"{"streams":["#);
        for _ in 0..3_000 {
            streams.push_str(r#"{"url":"https://cdn.example.org/a.mkv"},"#);
        }
        streams.push_str(r#"{"url":"https://cdn.example.org/b.mkv"}],"cacheMaxAge":60}"#);
        let value: serde_json::Value = serde_json::from_str(&streams).unwrap();
        let resp = StreamResponse::deserialize(&value).unwrap();
        assert_eq!(resp.streams.len(), 1);
        assert_eq!(resp.cache.cache_max_age, Some(60));

        let resp: StreamResponse = serde_json::from_str(&streams).unwrap();
        assert_eq!(resp.streams.len(), 1);
        assert_eq!(resp.cache.cache_max_age, Some(60));

        // Newly capped retained fields: config options, resource
        // types/idPrefixes, extra options, proxy header maps.
        let options: Vec<String> = (0..5_000).map(|i| format!("\"o{i}\"")).collect();
        let m: Manifest = serde_json::from_str(&format!(
            r#"{{"id":"org.example.x","version":"1","name":"X",
                "resources":[{{"name":"stream","types":[{}],"idPrefixes":[{}]}}],
                "types":["movie"],
                "catalogs":[{{"type":"movie","id":"top","extra":[
                    {{"name":"genre","options":[{}]}}]}}],
                "config":[{{"key":"q","type":"select","options":[{}]}}]}}"#,
            options.join(","),
            options.join(","),
            options.join(","),
            options.join(",")
        ))
        .unwrap();
        assert_eq!(m.config[0].options.as_ref().unwrap().len(), MAX_SUBTITLES);
        assert_eq!(m.resources[0].types().unwrap().len(), MAX_SUBTITLES);
        assert_eq!(m.resources[0].id_prefixes().unwrap().len(), MAX_SUBTITLES);
        assert_eq!(
            m.catalogs[0].extra[0].options.as_ref().unwrap().len(),
            MAX_SUBTITLES
        );

        let headers: Vec<String> = (0..1_000).map(|i| format!("\"X-H{i}\":\"v\"")).collect();
        let stream: Stream = serde_json::from_str(&format!(
            r#"{{"url":"https://cdn.example.org/a.mkv","behaviorHints":
                {{"proxyHeaders":{{"request":{{{}}}}}}}}}"#,
            headers.join(",")
        ))
        .unwrap();
        assert_eq!(
            stream.behavior_hints.proxy_headers.unwrap().request.len(),
            128
        );
    }

    #[test]
    fn debug_never_prints_secrets_s4() {
        const SECRET: &str = "SECRETTOKEN1234567890abcdef";
        let stream: Stream = serde_json::from_str(&format!(
            r#"{{"url":"https://cdn.example.org/{SECRET}/movie.mkv?sig={SECRET}",
                "externalUrl":"https://svc.example.org/{SECRET}",
                "name":"{SECRET}",
                "subtitles":[{{"id":"1","url":"https://cdn.example.org/{SECRET}.srt","lang":"eng"}}],
                "behaviorHints":{{"filename":"{SECRET}.mkv",
                    "proxyHeaders":{{"request":{{"Cookie":"session={SECRET}",
                        "Authorization":"Bearer {SECRET}"}},
                        "response":{{"Set-Cookie":"{SECRET}"}}}}}}}}"#
        ))
        .unwrap();
        let debug = format!("{stream:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        // Serialize is the data/cache path, not display: round-trip intact.
        let reparsed: Stream =
            serde_json::from_value(serde_json::to_value(&stream).unwrap()).unwrap();
        assert_eq!(reparsed, stream);

        let manifest: Manifest = serde_json::from_str(&format!(
            r#"{{"id":"org.example.x","version":"1","name":"X",
                "resources":["catalog"],"types":["movie"],"catalogs":[],
                "logo":"https://example.org/{SECRET}/logo.png",
                "config":[{{"key":"apiKey","type":"password","default":"{SECRET}",
                    "future":"{SECRET}"}}],
                "epgProvider":{{"token":"{SECRET}"}}}}"#
        ))
        .unwrap();
        let debug = format!("{manifest:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        let reparsed: Manifest =
            serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
        assert_eq!(reparsed, manifest);
    }

    #[test]
    fn storage_json_strips_secrets_and_unknown_extras_f6() {
        const SECRET: &str = "SECRETTOKEN1234567890abcdef";
        // Every secret-shaped / unknown place a raw manifest can
        // carry a value: unknown top-level field, config default,
        // config unknown subfield (nested), addonCatalogs unknown
        // subfield, raw top-level epgProvider object.
        let raw = format!(
            r#"{{"id":"org.example.x","version":"1","name":"X",
                "resources":["catalog","stream"],"types":["movie"],
                "catalogs":[{{"type":"movie","id":"top","name":"Top",
                    "extra":[{{"name":"genre","options":["Drama"]}}]}}],
                "apiKey":"{SECRET}",
                "config":[
                    {{"key":"apiKey","type":"password","title":"API key",
                      "default":"{SECRET}","required":true,
                      "futureHint":{{"token":"{SECRET}"}}}},
                    {{"key":"quality","type":"select","default":"hd",
                      "options":["sd","hd"]}}],
                "addonCatalogs":[{{"type":"movie","id":"other","name":"Other",
                    "futureField":"{SECRET}"}}],
                "epgProvider":{{"token":"{SECRET}"}},
                "behaviorHints":{{"configurable":true,"epgProvider":true}}}}"#
        );
        let manifest: Manifest = serde_json::from_str(&raw).unwrap();
        // Sanity: the parsed form really did retain the secrets, so
        // plain re-serialization would have persisted them.
        assert!(serde_json::to_string(&manifest).unwrap().contains(SECRET));

        let stored = manifest.to_storage_json().unwrap();
        assert!(!stored.contains(SECRET), "secret persisted: {stored}");
        assert!(!stored.contains("apiKey\":\""), "{stored}");
        assert!(!stored.contains("default"), "{stored}");
        assert!(!stored.contains("futureHint"), "{stored}");
        assert!(!stored.contains("futureField"), "{stored}");
        // The modelled hint survives; only the raw value is gone.
        assert!(
            stored.contains(r#""behaviorHints":{"configurable":true"#),
            "{stored}"
        );
        assert!(stored.contains(r#""epgProvider":true"#), "{stored}");

        // Round-trip: everything planning/consent/display use is
        // intact, and sanitizing is idempotent.
        let reparsed = Manifest::from_storage_json(&stored).unwrap();
        assert_eq!(reparsed, manifest.sanitized_for_storage());
        assert_eq!(reparsed.to_storage_json().unwrap(), stored);
        assert_eq!(reparsed.config.len(), 2);
        assert_eq!(reparsed.config[0].key, "apiKey");
        assert_eq!(reparsed.config[0].kind, "password");
        assert_eq!(reparsed.config[0].required, Some(true));
        assert_eq!(
            reparsed.config[1].options,
            Some(vec![serde_json::json!("sd"), serde_json::json!("hd")]),
            "declared select options are known fields, kept"
        );
        assert!(reparsed.supports("stream", "movie", None));
        assert!(reparsed.behavior_hints.epg_provider);
    }

    #[test]
    fn legacy_raw_storage_read_is_sanitized_f6() {
        const SECRET: &str = "SECRETTOKEN1234567890abcdef";
        // A pre-F6 row: raw response JSON stored verbatim.
        let legacy = format!(
            r#"{{"id":"org.example.x","version":"1","name":"X",
                "resources":["catalog"],"types":["movie"],"catalogs":[],
                "token":"{SECRET}",
                "config":[{{"key":"apiKey","type":"password",
                    "default":"{SECRET}","extra":{{"k":"{SECRET}"}}}}],
                "epgProvider":{{"token":"{SECRET}"}}}}"#
        );
        let manifest = Manifest::from_storage_json(&legacy).unwrap();
        assert_eq!(manifest.id, "org.example.x");
        assert!(manifest.config[0].default_value.is_none());
        assert!(manifest.config[0].extra.is_empty());
        assert!(manifest.epg_provider.is_none());
        assert!(
            !serde_json::to_string(&manifest).unwrap().contains(SECRET),
            "legacy secret survived the read path"
        );
        // Scrubbing the row is just re-storing the storage form.
        assert!(!manifest.to_storage_json().unwrap().contains(SECRET));
        // Unparsable legacy rows are an error, never surfaced raw.
        assert!(Manifest::from_storage_json("{corrupt").is_err());
        assert!(Manifest::from_storage_json(&format!(r#"{{"token":"{SECRET}"}}"#)).is_err());
    }
}
