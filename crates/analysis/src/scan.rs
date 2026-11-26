//! Value scans over memory images, the way a cheat search narrows down
//! where a game keeps a value: a first scan over a region ([`ScanSet::first`])
//! and next scans that compare the candidates with what they held at the
//! scan before ([`ScanSet::next`]).
//!
//! The semantics are Code Designer's scanner's (its `ValueScanEngine`),
//! which follows Cheat Engine: exact, not, greater, less, between and
//! unknown first scans; changed, unchanged, increased, decreased and
//! increased/decreased by next scans; integers of 1, 2, 4 and 8 bytes,
//! signed or not, floats and doubles (equal when they round to the value
//! as typed), strings and byte patterns with wildcards.
//!
//! A set keeps, for every candidate, the bytes it held at the last scan:
//! while there are many candidates as a copy of the whole region and a
//! bit per slot, otherwise as offsets and values.

use std::fmt;

/// Sets with at most this many candidates keep offsets and values rather
/// than the whole region.
pub const SPARSE_LIMIT: usize = 1_000_000;

/// What the scanned memory holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueType {
    /// An integer of 1, 2, 4 or 8 bytes.
    Int(u8),
    /// A 4-byte float.
    F32,
    /// An 8-byte float.
    F64,
    /// Text, compared byte for byte (Latin-1).
    String,
    /// A byte pattern, `??` matching any byte.
    Bytes,
}

impl ValueType {
    fn is_pattern(self) -> bool {
        matches!(self, Self::String | Self::Bytes)
    }
}

/// How a scan compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Compare {
    /// Equal to the value.
    Exact,
    /// Not equal to the value.
    Not,
    /// Greater than the value.
    Greater,
    /// Less than the value.
    Less,
    /// Between the value and the second value, inclusive.
    Between,
    /// Anything (first scans only): every slot is a candidate.
    Unknown,
    /// Different from the last scan.
    Changed,
    /// The same as at the last scan.
    Unchanged,
    /// Greater than at the last scan.
    Increased,
    /// Less than at the last scan.
    Decreased,
    /// Greater than at the last scan by the value.
    IncreasedBy,
    /// Less than at the last scan by the value.
    DecreasedBy,
}

impl Compare {
    /// Whether it compares with the last scan (so not a first scan).
    pub fn relative(self) -> bool {
        matches!(
            self,
            Self::Changed
                | Self::Unchanged
                | Self::Increased
                | Self::Decreased
                | Self::IncreasedBy
                | Self::DecreasedBy
        )
    }

    fn needs_value(self) -> bool {
        matches!(
            self,
            Self::Exact
                | Self::Not
                | Self::Greater
                | Self::Less
                | Self::Between
                | Self::IncreasedBy
                | Self::DecreasedBy
        )
    }
}

/// Why a scan could not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanError(pub String);

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScanError {}

fn error<T>(message: impl Into<String>) -> Result<T, ScanError> {
    Err(ScanError(message.into()))
}

/// A number as compared: integers exactly, floats as doubles.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Number {
    Int(i128),
    Float(f64),
}

/// A parsed scan: what to compare memory with, and how.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    value_type: ValueType,
    signed: bool,
    compare: Compare,
    a: Option<Number>,
    b: Option<Number>,
    /// Floats equal the value when this close (half a unit in the last
    /// place typed).
    tolerance: f64,
    /// The pattern, `None` for a wildcard.
    pattern: Vec<Option<u8>>,
}

impl Query {
    /// Parses a scan as a client types it. Integers are decimal, or hex
    /// with `0x` or when `hex` is set; floats are decimal.
    pub fn parse(
        value_type: ValueType,
        signed: bool,
        hex: bool,
        compare: Compare,
        value: &str,
        value2: &str,
    ) -> Result<Self, ScanError> {
        if let ValueType::Int(size) = value_type
            && !matches!(size, 1 | 2 | 4 | 8)
        {
            return error(format!("integers are 1, 2, 4 or 8 bytes, not {size}"));
        }
        let mut query = Self {
            value_type,
            signed,
            compare,
            a: None,
            b: None,
            tolerance: 0.0,
            pattern: Vec::new(),
        };
        if value_type.is_pattern() {
            match compare {
                Compare::Exact | Compare::Not => query.pattern = pattern(value_type, value)?,
                Compare::Changed | Compare::Unchanged => {}
                _ => {
                    return error(
                        "strings and byte patterns compare exact, not, changed or unchanged",
                    );
                }
            }
            return Ok(query);
        }
        if compare.needs_value() {
            query.a = Some(number(value_type, signed, hex, value)?);
            query.tolerance = tolerance(value_type, value);
        }
        if compare == Compare::Between {
            query.b = Some(number(value_type, signed, hex, value2)?);
        }
        Ok(query)
    }

    /// The value type.
    pub fn value_type(&self) -> ValueType {
        self.value_type
    }

    /// The comparison.
    pub fn compare(&self) -> Compare {
        self.compare
    }

    /// Bytes each candidate compares.
    fn size(&self) -> usize {
        match self.value_type {
            ValueType::Int(size) => usize::from(size),
            ValueType::F32 => 4,
            ValueType::F64 => 8,
            ValueType::String | ValueType::Bytes => self.pattern.len(),
        }
    }

    fn decode(&self, bytes: &[u8]) -> Number {
        decode(self.value_type, self.signed, bytes)
    }

    fn equal(&self, x: Number, y: Number) -> bool {
        match (x, y) {
            (Number::Float(x), Number::Float(y)) => (x - y).abs() < self.tolerance,
            _ => x == y,
        }
    }

    /// Whether `now` (and `before`, the bytes at the last scan) passes.
    fn test(&self, now: &[u8], before: Option<&[u8]>) -> bool {
        if self.value_type.is_pattern() {
            return match self.compare {
                Compare::Exact => matches_pattern(now, &self.pattern),
                Compare::Not => !matches_pattern(now, &self.pattern),
                Compare::Changed => before.is_some_and(|b| b != now),
                Compare::Unchanged => before.is_some_and(|b| b == now),
                _ => false,
            };
        }
        let x = self.decode(now);
        let previous = || before.map(|b| self.decode(b));
        let a = self.a.unwrap_or(Number::Int(0));
        match self.compare {
            Compare::Exact => self.equal(x, a),
            Compare::Not => !is_nan(x) && !self.equal(x, a),
            Compare::Greater => greater(x, a),
            Compare::Less => greater(a, x),
            Compare::Between => {
                let b = self.b.unwrap_or(a);
                let (lo, hi) = if greater(a, b) { (b, a) } else { (a, b) };
                !greater(lo, x) && !greater(x, hi) && !is_nan(x)
            }
            Compare::Unknown => true,
            Compare::Changed => before.is_some_and(|b| b != now),
            Compare::Unchanged => before.is_some_and(|b| b == now),
            Compare::Increased => previous().is_some_and(|p| greater(x, p)),
            Compare::Decreased => previous().is_some_and(|p| greater(p, x)),
            Compare::IncreasedBy => previous().is_some_and(|p| self.equal(minus(x, p), a)),
            Compare::DecreasedBy => previous().is_some_and(|p| self.equal(minus(p, x), a)),
        }
    }
}

fn is_nan(x: Number) -> bool {
    matches!(x, Number::Float(f) if f.is_nan())
}

fn as_float(x: Number) -> f64 {
    match x {
        Number::Int(i) => i as f64,
        Number::Float(f) => f,
    }
}

fn greater(x: Number, y: Number) -> bool {
    match (x, y) {
        (Number::Int(x), Number::Int(y)) => x > y,
        _ => as_float(x) > as_float(y),
    }
}

fn minus(x: Number, y: Number) -> Number {
    match (x, y) {
        (Number::Int(x), Number::Int(y)) => Number::Int(x - y),
        _ => Number::Float(as_float(x) - as_float(y)),
    }
}

fn decode(value_type: ValueType, signed: bool, bytes: &[u8]) -> Number {
    let mut raw = [0u8; 8];
    let n = bytes.len().min(8);
    raw[..n].copy_from_slice(&bytes[..n]);
    let bits = u64::from_le_bytes(raw);
    match value_type {
        ValueType::F32 => Number::Float(f64::from(f32::from_bits(bits as u32))),
        ValueType::F64 => Number::Float(f64::from_bits(bits)),
        ValueType::Int(size) => {
            let width = u32::from(size) * 8;
            let unsigned = if width == 64 { bits } else { bits & ((1 << width) - 1) };
            if signed && width < 64 && unsigned >> (width - 1) != 0 {
                Number::Int(i128::from(unsigned) - (1i128 << width))
            } else if signed && width == 64 {
                Number::Int(i128::from(unsigned as i64))
            } else {
                Number::Int(i128::from(unsigned))
            }
        }
        ValueType::String | ValueType::Bytes => Number::Int(0),
    }
}

/// `text` as a number of `value_type`, kept in its signedness so it
/// compares with memory as decoded.
fn number(value_type: ValueType, signed: bool, hex: bool, text: &str) -> Result<Number, ScanError> {
    let t = text.trim();
    if t.is_empty() {
        return error("enter a value to scan for");
    }
    let ValueType::Int(size) = value_type else {
        return t
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Number::Float)
            .ok_or_else(|| ScanError(format!("{t:?} is not a number")));
    };
    let (negative, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t),
    };
    let magnitude =
        if let Some(h) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
            u128::from_str_radix(h, 16)
        } else if hex {
            u128::from_str_radix(digits, 16)
        } else {
            digits.parse::<u128>()
        }
        .map_err(|_| ScanError(format!("{t:?} is not a whole number")))?;
    let mut n = i128::try_from(magnitude).map_err(|_| ScanError(format!("{t} is too large")))?;
    if negative {
        n = -n;
    }
    let bits = u32::from(size) * 8;
    let max = 1i128 << bits;
    if n < -(max / 2) || n >= max {
        return error(format!("{t} does not fit in {bits} bits"));
    }
    if signed && n >= max / 2 {
        n -= max;
    }
    if !signed && n < 0 {
        n += max;
    }
    Ok(Number::Int(n))
}

/// Floats equal a typed value when they round to it: half a unit in its
/// last decimal place.
fn tolerance(value_type: ValueType, text: &str) -> f64 {
    if !matches!(value_type, ValueType::F32 | ValueType::F64) {
        return 0.0;
    }
    let t = text.trim();
    let decimals = t.find('.').map_or(0, |dot| t.len() - dot - 1);
    0.5 * 10f64.powi(-(decimals as i32))
}

/// `text` as a pattern: a string's bytes, or hex bytes with `??` (or
/// `**`) for any byte.
fn pattern(value_type: ValueType, text: &str) -> Result<Vec<Option<u8>>, ScanError> {
    if value_type == ValueType::String {
        if text.is_empty() {
            return error("enter the text to search for");
        }
        // Latin-1: characters above U+00FF cannot be in game text.
        return text
            .chars()
            .map(|c| u8::try_from(u32::from(c)).map(Some))
            .collect::<Result<_, _>>()
            .map_err(|_| ScanError(format!("{text:?} is not Latin-1 text")));
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return error("enter a byte pattern, e.g. \"DE AD ?? EF\"");
    }
    if compact.len() % 2 != 0 || !compact.is_ascii() {
        return error("byte patterns need two hex digits per byte");
    }
    let bytes: Vec<Option<u8>> = (0..compact.len())
        .step_by(2)
        .map(|i| match &compact[i..i + 2] {
            "??" | "**" => Ok(None),
            pair => u8::from_str_radix(pair, 16)
                .map(Some)
                .map_err(|_| ScanError(format!("{pair:?} is not a hex byte (?? for any)"))),
        })
        .collect::<Result<_, _>>()?;
    if bytes.iter().all(Option::is_none) {
        return error("a pattern cannot be all wildcards");
    }
    Ok(bytes)
}

fn matches_pattern(bytes: &[u8], pattern: &[Option<u8>]) -> bool {
    bytes.len() >= pattern.len()
        && pattern.iter().zip(bytes).all(|(want, &b)| want.is_none_or(|w| w == b))
}

/// The candidates of a scan and the bytes each held when last scanned.
#[derive(Clone, Debug)]
enum Candidates {
    /// The region as it was, and which slots are candidates (`None`:
    /// all of them).
    Dense { region: Vec<u8>, mask: Option<Vec<u64>> },
    /// Offsets into the region, ascending, and their bytes (`size` each).
    Sparse { offsets: Vec<u32>, values: Vec<u8> },
}

/// What a next scan needs to read now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Needs<'a> {
    /// The whole region.
    Region {
        /// Bytes from the set's start.
        len: usize,
    },
    /// Some bytes at each candidate.
    Values {
        /// Offsets from the set's start.
        offsets: &'a [u32],
        /// Bytes at each.
        size: usize,
    },
}

/// What memory holds now, as [`ScanSet::needs`] asked.
#[derive(Clone, Debug)]
pub enum Current {
    /// The whole region.
    Region(Vec<u8>),
    /// The bytes at each candidate.
    Values {
        /// `size` bytes for each offset, back to back.
        bytes: Vec<u8>,
        /// Whether each could be read.
        readable: Vec<bool>,
    },
}

/// A scan's result: the candidates still in.
#[derive(Clone, Debug)]
pub struct ScanSet {
    /// Where the region starts (an address or offset; results add to it).
    start: u64,
    len: usize,
    value_type: ValueType,
    signed: bool,
    /// Bytes a candidate compares.
    size: usize,
    /// Distance between slots.
    step: usize,
    count: usize,
    scans: u32,
    candidates: Candidates,
}

fn bit(mask: &[u64], slot: usize) -> bool {
    mask[slot / 64] >> (slot % 64) & 1 != 0
}

impl ScanSet {
    /// The first scan of `region` (memory from `start`), every `step`
    /// bytes (0: the value's size; patterns go byte by byte).
    pub fn first(
        region: Vec<u8>,
        start: u64,
        query: &Query,
        step: usize,
    ) -> Result<Self, ScanError> {
        if query.compare.relative() {
            return error("that comparison needs a previous scan");
        }
        if query.value_type.is_pattern() && query.compare != Compare::Exact {
            return error("string and byte pattern first scans are exact");
        }
        let size = query.size();
        let step = if step > 0 {
            step
        } else if query.value_type.is_pattern() {
            1
        } else {
            size
        };
        let slots = slots(region.len(), size, step);
        let mut set = Self {
            start,
            len: region.len(),
            value_type: query.value_type,
            signed: query.signed,
            size,
            step,
            count: 0,
            scans: 1,
            candidates: Candidates::Dense { region: Vec::new(), mask: None },
        };
        if query.compare == Compare::Unknown {
            set.count = slots;
            set.candidates = Candidates::Dense { region, mask: None };
            return Ok(set);
        }
        let mut mask = vec![0u64; slots.div_ceil(64)];
        let mut count = 0;
        for slot in 0..slots {
            let at = slot * step;
            if query.test(&region[at..at + size], None) {
                mask[slot / 64] |= 1 << (slot % 64);
                count += 1;
            }
        }
        set.count = count;
        set.candidates = Candidates::Dense { region, mask: Some(mask) };
        set.thin();
        Ok(set)
    }

    /// Switches to offsets and values once there are few enough.
    fn thin(&mut self) {
        let Candidates::Dense { region, mask } = &self.candidates else { return };
        if self.count > SPARSE_LIMIT {
            return;
        }
        let mut offsets = Vec::with_capacity(self.count);
        let mut values = Vec::with_capacity(self.count * self.size);
        for slot in 0..slots(region.len(), self.size, self.step) {
            if mask.as_ref().is_none_or(|m| bit(m, slot)) {
                let at = slot * self.step;
                offsets.push(at as u32);
                values.extend_from_slice(&region[at..at + self.size]);
            }
        }
        self.candidates = Candidates::Sparse { offsets, values };
    }

    /// What the next scan needs to read.
    pub fn needs(&self) -> Needs<'_> {
        match &self.candidates {
            Candidates::Dense { .. } => Needs::Region { len: self.len },
            Candidates::Sparse { offsets, .. } => Needs::Values { offsets, size: self.size },
        }
    }

    /// The next scan: the candidates that pass `query` now. Its value type
    /// is this set's (a pattern's new value must be as long).
    pub fn next(&self, current: Current, query: &Query) -> Result<Self, ScanError> {
        if query.compare == Compare::Unknown {
            return error("unknown is a first scan only");
        }
        if query.value_type != self.value_type || query.signed != self.signed {
            return error("a next scan compares the same value type as the first");
        }
        if self.value_type.is_pattern()
            && !query.pattern.is_empty()
            && query.pattern.len() != self.size
        {
            return error(format!(
                "the new value must be {} bytes long, like the first",
                self.size
            ));
        }
        let size = self.size;
        let mut next = Self { scans: self.scans + 1, count: 0, ..self.clone() };
        match (&self.candidates, current) {
            (Candidates::Dense { region: before, mask }, Current::Region(now)) => {
                if now.len() != self.len {
                    return error("the region read is not the scanned region");
                }
                let slots = slots(now.len(), size, self.step);
                let mut out = vec![0u64; slots.div_ceil(64)];
                let mut count = 0;
                for slot in 0..slots {
                    if mask.as_ref().is_some_and(|m| !bit(m, slot)) {
                        continue;
                    }
                    let at = slot * self.step;
                    if query.test(&now[at..at + size], Some(&before[at..at + size])) {
                        out[slot / 64] |= 1 << (slot % 64);
                        count += 1;
                    }
                }
                next.count = count;
                next.candidates = Candidates::Dense { region: now, mask: Some(out) };
                next.thin();
            }
            (Candidates::Sparse { offsets, values }, Current::Values { bytes, readable }) => {
                if readable.len() != offsets.len() || bytes.len() != offsets.len() * size {
                    return error("the values read are not the candidates'");
                }
                let mut kept = Vec::new();
                let mut kept_values = Vec::new();
                for (i, &offset) in offsets.iter().enumerate() {
                    let now = &bytes[i * size..(i + 1) * size];
                    if readable[i] && query.test(now, Some(&values[i * size..(i + 1) * size])) {
                        kept.push(offset);
                        kept_values.extend_from_slice(now);
                    }
                }
                next.count = kept.len();
                next.candidates = Candidates::Sparse { offsets: kept, values: kept_values };
            }
            _ => return error("read what the set needs (see needs)"),
        }
        Ok(next)
    }

    /// Candidates still in.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Scans so far, the first included.
    pub fn scans(&self) -> u32 {
        self.scans
    }

    /// Where the region starts.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// Bytes each candidate compares.
    pub fn size(&self) -> usize {
        self.size
    }

    /// The value type.
    pub fn value_type(&self) -> ValueType {
        self.value_type
    }

    /// Whether integers are signed.
    pub fn signed(&self) -> bool {
        self.signed
    }

    /// Up to `limit` candidates from the `from`th: each one's address
    /// (start plus offset) and the bytes it held at the last scan.
    pub fn page(&self, from: usize, limit: usize) -> Vec<(u64, &[u8])> {
        let size = self.size;
        match &self.candidates {
            Candidates::Sparse { offsets, values } => offsets
                .iter()
                .enumerate()
                .skip(from)
                .take(limit)
                .map(|(i, &o)| (self.start + u64::from(o), &values[i * size..(i + 1) * size]))
                .collect(),
            Candidates::Dense { region, mask } => (0..slots(region.len(), size, self.step))
                .filter(|&slot| mask.as_ref().is_none_or(|m| bit(m, slot)))
                .skip(from)
                .take(limit)
                .map(|slot| {
                    let at = slot * self.step;
                    (self.start + at as u64, &region[at..at + size])
                })
                .collect(),
        }
    }

    /// Bytes the set keeps (for limiting how many sets a server holds).
    pub fn footprint(&self) -> usize {
        match &self.candidates {
            Candidates::Dense { region, mask } => {
                region.len() + mask.as_ref().map_or(0, |m| m.len() * 8)
            }
            Candidates::Sparse { offsets, values } => offsets.len() * 4 + values.len(),
        }
    }

    /// `bytes` (a candidate's) as text: the number, or the string or bytes.
    pub fn format(&self, bytes: &[u8]) -> String {
        format_value(self.value_type, self.signed, bytes)
    }
}

/// `bytes` of `value_type` as a person reads them.
pub fn format_value(value_type: ValueType, signed: bool, bytes: &[u8]) -> String {
    match value_type {
        ValueType::String => bytes
            .iter()
            .map(|&b| if (0x20..0x7f).contains(&b) { char::from(b) } else { '.' })
            .collect(),
        ValueType::Bytes => bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "),
        _ => match decode(value_type, signed, bytes) {
            Number::Int(i) => i.to_string(),
            Number::Float(f) => format!("{f}"),
        },
    }
}

/// Slots of `size` bytes every `step` bytes in a region of `len` bytes.
fn slots(len: usize, size: usize, step: usize) -> usize {
    if len < size || step == 0 { 0 } else { (len - size) / step + 1 }
}

/// Spans where `a` and `b` differ, compared in `unit`-byte words: start
/// offset and length, at most `limit` of them from offset `from`.
pub fn diff(a: &[u8], b: &[u8], unit: usize, from: usize, limit: usize) -> Vec<(usize, usize)> {
    let unit = unit.max(1);
    let len = a.len().min(b.len());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut at = from - from % unit;
    while at < len && spans.len() <= limit {
        let end = (at + unit).min(len);
        if a[at..end] != b[at..end] {
            match spans.last_mut() {
                Some((start, length)) if *start + *length == at => *length = end - *start,
                _ => spans.push((at, end - at)),
            }
        }
        at = end;
    }
    spans.truncate(limit);
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(t: ValueType, compare: Compare, value: &str) -> Query {
        Query::parse(t, false, false, compare, value, "").unwrap()
    }

    #[test]
    fn numbers_parse_as_typed() {
        let u32 = ValueType::Int(4);
        assert_eq!(number(u32, false, false, "100").unwrap(), Number::Int(100));
        assert_eq!(number(u32, false, false, "0x64").unwrap(), Number::Int(100));
        assert_eq!(number(u32, false, true, "64").unwrap(), Number::Int(100));
        assert_eq!(number(u32, false, false, "-1").unwrap(), Number::Int(0xffff_ffff));
        assert_eq!(number(u32, true, false, "0xffffffff").unwrap(), Number::Int(-1));
        assert!(number(ValueType::Int(1), false, false, "256").is_err());
        assert!(number(u32, false, false, "ten").is_err());
    }

    #[test]
    fn floats_match_as_rounded() {
        let q = query(ValueType::F32, Compare::Exact, "100.5");
        assert!(q.test(&100.54f32.to_le_bytes(), None));
        assert!(!q.test(&100.56f32.to_le_bytes(), None));
        let q = query(ValueType::F32, Compare::Exact, "100");
        assert!(q.test(&100.4f32.to_le_bytes(), None));
    }

    #[test]
    fn first_then_next_scans_narrow_down() {
        let mut region = vec![0u8; 64];
        region[8..12].copy_from_slice(&100u32.to_le_bytes());
        region[40..44].copy_from_slice(&100u32.to_le_bytes());
        let set = ScanSet::first(
            region.clone(),
            0x1000,
            &query(ValueType::Int(4), Compare::Exact, "100"),
            0,
        )
        .unwrap();
        assert_eq!(set.count(), 2);
        assert!(matches!(set.needs(), Needs::Values { offsets: [8, 40], size: 4 }));

        let mut now = vec![0u8; 8];
        now[..4].copy_from_slice(&90u32.to_le_bytes());
        now[4..].copy_from_slice(&100u32.to_le_bytes());
        let current = Current::Values { bytes: now, readable: vec![true, true] };
        let next =
            set.next(current, &query(ValueType::Int(4), Compare::DecreasedBy, "10")).unwrap();
        assert_eq!(next.count(), 1);
        assert_eq!(next.page(0, 10), [(0x1008, &90u32.to_le_bytes()[..])]);
        assert_eq!(next.scans(), 2);
    }

    #[test]
    fn unknown_keeps_the_region_until_few_enough() {
        let region: Vec<u8> = (0..32u8).collect();
        let set =
            ScanSet::first(region.clone(), 0, &query(ValueType::Int(1), Compare::Unknown, ""), 0)
                .unwrap();
        assert_eq!(set.count(), 32);
        assert!(matches!(set.needs(), Needs::Region { len: 32 }));
        let mut now = region.clone();
        now[5] = 99;
        let next = set
            .next(Current::Region(now), &query(ValueType::Int(1), Compare::Changed, ""))
            .unwrap();
        assert_eq!(next.page(0, 10), [(5, &[99u8][..])]);
        assert!(matches!(next.needs(), Needs::Values { offsets: [5], .. }), "thinned out");
    }

    #[test]
    fn patterns_match_byte_by_byte_with_wildcards() {
        let region = b"xxDEADBEEFxxDEAD00EF".to_vec();
        let q = Query::parse(ValueType::String, false, false, Compare::Exact, "DEAD", "").unwrap();
        let set = ScanSet::first(region.clone(), 0, &q, 0).unwrap();
        assert_eq!(set.page(0, 10).iter().map(|p| p.0).collect::<Vec<_>>(), [2, 12]);
        let bytes = vec![0xde, 0xad, 0x12, 0xef, 0xde, 0xad, 0x34, 0x00];
        let q = Query::parse(ValueType::Bytes, false, false, Compare::Exact, "DE AD ?? EF", "")
            .unwrap();
        let set = ScanSet::first(bytes, 0, &q, 0).unwrap();
        assert_eq!(set.count(), 1);
        assert_eq!(set.format(set.page(0, 1)[0].1), "DE AD 12 EF");
    }

    #[test]
    fn relative_scans_need_a_previous_one() {
        let q = query(ValueType::Int(4), Compare::Increased, "");
        assert!(ScanSet::first(vec![0; 8], 0, &q, 0).is_err());
    }

    #[test]
    fn diff_merges_neighbouring_words() {
        let a = vec![0u8; 32];
        let mut b = a.clone();
        b[4] = 1;
        b[9] = 1;
        b[20] = 1;
        assert_eq!(diff(&a, &b, 4, 0, 10), [(4, 8), (20, 4)]);
        assert_eq!(diff(&a, &b, 4, 12, 10), [(20, 4)]);
        assert_eq!(diff(&a, &b, 4, 0, 1), [(4, 8)]);
    }
}
