//! Boolean filter queries over image metadata (people/faces, tags, AI
//! captions, face counts) and file paths.
//!
//! Grammar (highest to lowest precedence):
//!   expr     := or_expr
//!   or_expr  := and_expr ( ('|' | 'OR') and_expr )*
//!   and_expr := not_expr ( ('&' | 'AND')? not_expr )*
//!   not_expr := ('-' | '!') not_expr | primary
//!   primary  := '(' expr ')' | comma_or
//!   comma_or := atom ( ',' atom )*
//!
//! Inline comma-OR (`@alice,@bob #beach`) means `(@alice OR @bob) AND #beach`
//! without needing parentheses. Incomplete trailing operators or unclosed
//! quotes/parens are tolerated so live filtering never flickers empty while typing.

use std::path::Path;

use gtk::glib;

use crate::meta::ImageMeta;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateRange {
    /// Inclusive Unix timestamp bounds (local timezone).
    pub start: Option<i64>,
    pub end: Option<i64>,
}

impl DateRange {
    fn matches_ts(&self, ts: i64) -> bool {
        self.start.is_none_or(|lo| ts >= lo) && self.end.is_none_or(|hi| ts <= hi)
    }

    fn overlaps(&self, lo: i64, hi: i64) -> bool {
        self.start.is_none_or(|s| hi >= s) && self.end.is_none_or(|e| lo <= e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    /// Minutes since local midnight (`0..=1439`). Supports wraparound (`start > end`, e.g. `22:00-04:00`).
    pub start: u16,
    pub end: u16,
}

impl TimeRange {
    fn matches_ts(&self, ts: i64) -> bool {
        let Ok(dt) = glib::DateTime::from_unix_local(ts) else { return false };
        let mins = (dt.hour() as u16) * 60 + (dt.minute() as u16);
        if self.start <= self.end {
            mins >= self.start && mins <= self.end
        } else {
            mins >= self.start || mins <= self.end
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceCount {
    Exact(usize),
    AtLeast(usize),
    AtMost(usize),
    Range(usize, usize),
}

impl FaceCount {
    fn matches(&self, n: usize) -> bool {
        match *self {
            FaceCount::Exact(k) => n == k,
            FaceCount::AtLeast(k) => n >= k,
            FaceCount::AtMost(k) => n <= k,
            FaceCount::Range(lo, hi) => n >= lo && n <= hi,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonthRange {
    /// Inclusive calendar months `1..=12`. Supports wraparound (`start > end`, e.g. `12..=2` for winter).
    pub start: u8,
    pub end: u8,
}

impl MonthRange {
    fn contains(&self, month: u8) -> bool {
        if self.start <= self.end {
            month >= self.start && month <= self.end
        } else {
            month >= self.start || month <= self.end
        }
    }

    fn matches_ts(&self, ts: i64) -> bool {
        let Ok(dt) = glib::DateTime::from_unix_local(ts) else { return false };
        self.contains(dt.month() as u8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputedTag {
    Faces(FaceCount),
    Months(MonthRange),
    Time(TimeRange),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Atom {
    /// Matches across people, tags, caption, and file path.
    Any(String),
    /// `@alice`, `p:alice`, `person:alice`, `face:alice`
    Person(String),
    /// `#sunset`, `t:sunset`, `tag:sunset`
    Tag(String),
    /// Hardcoded computed `#` tag (`#solo`, `#duo`, `#group`, `#nofaces`, `#jan`..`#dec`,
    /// `#spring`/`#summer`/`#autumn`/`#winter`, `#morning`/`#afternoon`/`#evening`/`#night`),
    /// matching its computed rule OR an explicit AI tag of the same name.
    ComputedTag { kind: ComputedTag, tag: String },
    /// `d:smiling`, `desc:smiling`, `caption:smiling`
    Caption(String),
    /// `loc:munich`, `location:italy`, `place:bavaria`
    Location(String),
    /// `file:IMG_`, `dir:alps`, `path:2026`
    Path(String),
    /// `faces:0`, `faces:1`, `faces:2+`, `faces:1-3`, `faces:<=2`, `faces:>=2`
    Faces(FaceCount),
    /// Calendar dates & ranges: `2024`, `22-26`, `04.26-03.27`, `2026-04`, `15.04.26`, `>=2024`, `date:22`
    Date(DateRange),
    /// Recurring month or month range across all years: `january`, `month:jan`, `month:12-2`, `dec-feb`
    Months(MonthRange),
    /// Time of day & ranges: `18:00-22:00`, `22:00-04:00`, `time:18-22`, `time:>=20:00`
    Time(TimeRange),
    /// `tagged` (has any AI metadata row) / `untagged`
    Tagged(bool),
    /// GPS area, e.g. from the map view: `near:52.95/13.2/3km`, `area:S/W/N/E` (degrees)
    Geo(GeoArea),
}

/// Coordinates in 1e-5 degrees (~1 m) so the query stays `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeoArea {
    Near { lat: i32, lon: i32, radius_m: u32 },
    Box { south: i32, west: i32, north: i32, east: i32 },
}

const GEO_SCALE: f64 = 1e5;

impl GeoArea {
    pub fn near(lat: f64, lon: f64, radius_m: f64) -> Self {
        GeoArea::Near {
            lat: (lat * GEO_SCALE).round() as i32,
            lon: (lon * GEO_SCALE).round() as i32,
            radius_m: radius_m.round().max(1.0) as u32,
        }
    }

    pub fn bbox(south: f64, west: f64, north: f64, east: f64) -> Self {
        let s = |v: f64| (v * GEO_SCALE).round() as i32;
        GeoArea::Box { south: s(south.min(north)), west: s(west), north: s(south.max(north)), east: s(east) }
    }

    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        match *self {
            GeoArea::Near { lat: clat, lon: clon, radius_m } => {
                haversine_m(lat, lon, clat as f64 / GEO_SCALE, clon as f64 / GEO_SCALE) <= radius_m as f64
            }
            GeoArea::Box { south, west, north, east } => {
                let (lat, lon) = ((lat * GEO_SCALE).round() as i32, (lon * GEO_SCALE).round() as i32);
                let in_lon = if west <= east { (west..=east).contains(&lon) } else { lon >= west || lon <= east };
                (south..=north).contains(&lat) && in_lon
            }
        }
    }

    /// The query word for this area (`near:…` / `area:…`), short but ~1 m precise.
    pub fn token(&self) -> String {
        let d = |v: i32| {
            let s = format!("{:.5}", v as f64 / GEO_SCALE);
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        };
        match *self {
            GeoArea::Near { lat, lon, radius_m } if radius_m % 1000 == 0 => {
                format!("near:{}/{}/{}km", d(lat), d(lon), radius_m / 1000)
            }
            GeoArea::Near { lat, lon, radius_m } => format!("near:{}/{}/{radius_m}m", d(lat), d(lon)),
            GeoArea::Box { south, west, north, east } => {
                format!("area:{}/{}/{}/{}", d(south), d(west), d(north), d(east))
            }
        }
    }

    fn parse(key: &str, value: &str) -> Option<Self> {
        let parts: Vec<&str> = value.split('/').collect();
        let num = |s: &str| s.trim().parse::<f64>().ok().filter(|v| v.is_finite());
        match (key, parts.as_slice()) {
            ("near", [lat, lon, rest @ ..]) if rest.len() <= 1 => {
                let (lat, lon) = (num(lat)?, num(lon)?);
                let radius = match rest.first() {
                    None => 1000.0,
                    Some(r) => {
                        let r = r.trim();
                        if let Some(km) = r.strip_suffix("km") {
                            num(km)? * 1000.0
                        } else if let Some(m) = r.strip_suffix('m') {
                            num(m)?
                        } else {
                            num(r)? * 1000.0
                        }
                    }
                };
                ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) && radius > 0.0)
                    .then(|| GeoArea::near(lat, lon, radius))
            }
            ("area", [s, w, n, e]) => Some(GeoArea::bbox(num(s)?, num(w)?, num(n)?, num(e)?)),
            _ => None,
        }
    }
}

fn is_geo_word(word: &str) -> bool {
    let lower = word.trim_start_matches(['-', '!']).to_ascii_lowercase();
    lower.starts_with("near:") || lower.starts_with("area:")
}

/// Great-circle distance in metres.
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * a.sqrt().min(1.0).asin()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Atom(Atom),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    pub raw: String,
    pub expr: Option<Expr>,
}

impl Query {
    pub fn parse(input: &str) -> Self {
        let raw = input.trim().to_string();
        let tokens = tokenize(&raw);
        let mut parser = Parser { tokens: &tokens, pos: 0 };
        let expr = parser.parse_or();
        Query { raw, expr }
    }

    pub fn is_empty(&self) -> bool {
        self.expr.is_none()
    }

    /// The same query without its `near:` / `area:` words.
    pub fn without_geo(&self) -> Query {
        let kept: Vec<&str> = self.raw.split_whitespace().filter(|w| !is_geo_word(w)).collect();
        Query::parse(&kept.join(" "))
    }

    /// The query with its geo words replaced by `area`.
    pub fn with_geo(&self, area: &GeoArea) -> Query {
        let mut kept: Vec<String> =
            self.raw.split_whitespace().filter(|w| !is_geo_word(w)).map(str::to_string).collect();
        kept.push(area.token());
        Query::parse(&kept.join(" "))
    }

    pub fn matches(&self, path: &Path, meta: Option<&ImageMeta>) -> bool {
        let Some(expr) = &self.expr else { return true };
        let path_lower = path.to_string_lossy().to_lowercase();
        eval(expr, &path_lower, meta)
    }

    /// Zero-allocation matcher when the caller already cached `path_lower`.
    pub fn matches_lower(&self, path_lower: &str, meta: Option<&ImageMeta>) -> bool {
        let Some(expr) = &self.expr else { return true };
        eval(expr, path_lower, meta)
    }
}

fn eval(expr: &Expr, path_lower: &str, meta: Option<&ImageMeta>) -> bool {
    match expr {
        Expr::Atom(atom) => eval_atom(atom, path_lower, meta),
        Expr::Not(inner) => !eval(inner, path_lower, meta),
        Expr::And(terms) => terms.iter().all(|e| eval(e, path_lower, meta)),
        Expr::Or(terms) => terms.iter().any(|e| eval(e, path_lower, meta)),
    }
}

fn eval_atom(atom: &Atom, path_lower: &str, meta: Option<&ImageMeta>) -> bool {
    match atom {
        Atom::Any(needle) => {
            if let Some(m) = meta {
                if m.people.iter().any(|p| p.contains(needle))
                    || m.tags.iter().any(|t| t.contains(needle))
                    || m.caption_lower.contains(needle)
                    || m.location_lower.contains(needle)
                {
                    return true;
                }
            }
            path_lower.contains(needle)
        }
        Atom::Person(needle) => meta.is_some_and(|m| m.people.iter().any(|p| p.contains(needle))),
        Atom::Tag(needle) => meta.is_some_and(|m| m.tags.iter().any(|t| t.contains(needle))),
        Atom::ComputedTag { kind, tag } => {
            if meta.is_some_and(|m| m.tags.iter().any(|t| t == tag)) {
                return true;
            }
            match kind {
                ComputedTag::Faces(range) => meta.is_some_and(|m| range.matches(m.face_count)),
                ComputedTag::Months(range) => matches_month_range(range, path_lower, meta),
                ComputedTag::Time(range) => meta.and_then(|m| m.mtime).is_some_and(|ts| range.matches_ts(ts)),
            }
        }
        Atom::Caption(needle) => meta.is_some_and(|m| m.caption_lower.contains(needle)),
        Atom::Location(needle) => meta.is_some_and(|m| m.location_lower.contains(needle)),
        Atom::Path(needle) => path_lower.contains(needle),
        Atom::Faces(range) => meta.is_some_and(|m| range.matches(m.face_count)),
        Atom::Date(range) => {
            if let Some(ts) = meta.and_then(|m| m.mtime) {
                range.matches_ts(ts)
            } else if let Some((lo, hi)) = infer_date_bounds_from_path(path_lower) {
                range.overlaps(lo, hi)
            } else {
                false
            }
        }
        Atom::Months(range) => matches_month_range(range, path_lower, meta),
        Atom::Time(range) => meta.and_then(|m| m.mtime).is_some_and(|ts| range.matches_ts(ts)),
        Atom::Tagged(want) => meta.is_some() == *want,
        Atom::Geo(area) => meta.and_then(|m| m.coords).is_some_and(|(lat, lon)| area.contains(lat, lon)),
    }
}

fn matches_month_range(range: &MonthRange, path_lower: &str, meta: Option<&ImageMeta>) -> bool {
    if let Some(ts) = meta.and_then(|m| m.mtime) {
        range.matches_ts(ts)
    } else if let Some(month) = infer_month_from_path(path_lower) {
        range.contains(month)
    } else {
        false
    }
}

// ── lexer ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    LParen,
    RParen,
    Or,
    And,
    Not,
    Comma,
    /// A single term (possibly quoted, possibly with `@`, `#`, or `key:` prefix).
    Word { prefix: Option<char>, key: Option<String>, value: String, quoted: bool },
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            '|' => {
                out.push(Token::Or);
                i += 1;
            }
            '&' => {
                out.push(Token::And);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '-' | '!' => {
                // Only treat as unary NOT if followed by something (not a bare hyphen).
                out.push(Token::Not);
                i += 1;
            }
            _ => {
                let mut prefix = None;
                if matches!(c, '@' | '#') {
                    prefix = Some(c);
                    i += 1;
                }
                let mut key = None;
                let (value, quoted) = if i < chars.len() && chars[i] == '"' {
                    i += 1;
                    let start = i;
                    while i < chars.len() && chars[i] != '"' {
                        i += 1;
                    }
                    let val: String = chars[start..i].iter().collect();
                    if i < chars.len() && chars[i] == '"' {
                        i += 1;
                    }
                    (val, true)
                } else {
                    let start = i;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], '(' | ')' | '|' | '&' | ',')
                    {
                        if chars[i] == ':' && prefix.is_none() && key.is_none() && i > start {
                            let candidate: String = chars[start..i].iter().collect();
                            let lower = candidate.to_ascii_lowercase();
                            if matches!(
                                lower.as_str(),
                                "p" | "person"
                                    | "face"
                                    | "t"
                                    | "tag"
                                    | "d"
                                    | "desc"
                                    | "caption"
                                    | "loc"
                                    | "location"
                                    | "place"
                                    | "file"
                                    | "dir"
                                    | "path"
                                    | "faces"
                                    | "date"
                                    | "when"
                                    | "year"
                                    | "month"
                                    | "time"
                                    | "near"
                                    | "area"
                            ) {
                                key = Some(lower);
                                i += 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                    if key.is_some() {
                        if i < chars.len() && chars[i] == '"' {
                            i += 1;
                            let vstart = i;
                            while i < chars.len() && chars[i] != '"' {
                                i += 1;
                            }
                            let val: String = chars[vstart..i].iter().collect();
                            if i < chars.len() && chars[i] == '"' {
                                i += 1;
                            }
                            (val, true)
                        } else {
                            let vstart = i;
                            while i < chars.len()
                                && !chars[i].is_whitespace()
                                && !matches!(chars[i], '(' | ')' | '|' | '&' | ',')
                            {
                                i += 1;
                            }
                            (chars[vstart..i].iter().collect(), false)
                        }
                    } else {
                        (chars[start..i].iter().collect(), false)
                    }
                };

                if !quoted && prefix.is_none() && key.is_none() {
                    if value == "OR" {
                        out.push(Token::Or);
                        continue;
                    }
                    if value == "AND" {
                        out.push(Token::And);
                        continue;
                    }
                    if value == "NOT" {
                        out.push(Token::Not);
                        continue;
                    }
                }
                if !value.is_empty() {
                    out.push(Token::Word { prefix, key, value, quoted });
                }
            }
        }
    }
    out
}

// ── parser ───────────────────────────────────────────────────────────────

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn parse_or(&mut self) -> Option<Expr> {
        let mut terms = Vec::new();
        while let Some(tok) = self.peek() {
            if matches!(tok, Token::RParen) {
                break;
            }
            if matches!(tok, Token::Or | Token::And | Token::Comma) {
                self.next();
                continue;
            }
            if let Some(lhs) = self.parse_and() {
                terms.push(lhs);
            } else {
                break;
            }
            if matches!(self.peek(), Some(Token::Or)) {
                self.next();
            } else {
                break;
            }
        }
        match terms.len() {
            0 => None,
            1 => terms.pop(),
            _ => Some(Expr::Or(terms)),
        }
    }

    fn parse_and(&mut self) -> Option<Expr> {
        let mut terms = Vec::new();
        while let Some(tok) = self.peek() {
            if matches!(tok, Token::Or | Token::RParen) {
                break;
            }
            if matches!(tok, Token::And) {
                self.next();
                continue;
            }
            if let Some(term) = self.parse_not() {
                terms.push(term);
            } else {
                break;
            }
        }
        match terms.len() {
            0 => None,
            1 => terms.pop(),
            _ => Some(Expr::And(terms)),
        }
    }

    fn parse_not(&mut self) -> Option<Expr> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_not()?;
            return Some(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        match self.peek()? {
            Token::LParen => {
                self.next();
                let inner = self.parse_or();
                if matches!(self.peek(), Some(Token::RParen)) {
                    self.next();
                }
                inner
            }
            Token::Word { .. } => self.parse_comma_or(),
            Token::Comma => {
                self.next();
                self.parse_primary()
            }
            _ => None,
        }
    }

    /// Parse `a,b,c` as `Or([a, b, c])` binding tighter than space-AND.
    /// A qualifier on the first item (`@alice,bob`) carries over to bare
    /// following items (`@alice` OR `@bob`), unless overridden (`@alice,#sunset`).
    fn parse_comma_or(&mut self) -> Option<Expr> {
        let (first_atom, mut default_scope) = match self.next()? {
            Token::Word { prefix, key, value, quoted } => {
                let scope = (*prefix, key.clone());
                (word_to_atom(*prefix, key.as_deref(), value, *quoted)?, scope)
            }
            _ => return None,
        };
        let mut alts = vec![Expr::Atom(first_atom)];
        while matches!(self.peek(), Some(Token::Comma)) {
            self.next();
            match self.peek() {
                Some(Token::Word { prefix, key, value, quoted }) => {
                    let (p, k, v, q) = (*prefix, key.clone(), value.clone(), *quoted);
                    self.next();
                    let (eff_p, eff_k) = if p.is_none() && k.is_none() {
                        (default_scope.0, default_scope.1.as_deref())
                    } else {
                        default_scope = (p, k.clone());
                        (p, k.as_deref())
                    };
                    if let Some(atom) = word_to_atom(eff_p, eff_k, &v, q) {
                        alts.push(Expr::Atom(atom));
                    }
                }
                _ => break,
            }
        }
        match alts.len() {
            1 => alts.pop(),
            _ => Some(Expr::Or(alts)),
        }
    }
}

fn word_to_atom(prefix: Option<char>, key: Option<&str>, value: &str, quoted: bool) -> Option<Atom> {
    let lower = value.to_lowercase();
    match (prefix, key) {
        (Some('@'), _) => Some(Atom::Person(lower)),
        (Some('#'), _) | (_, Some("t" | "tag")) => {
            if !quoted {
                if let Some(kind) = parse_computed_tag(&lower) {
                    return Some(Atom::ComputedTag { kind, tag: lower });
                }
            }
            Some(Atom::Tag(lower))
        }
        (_, Some("p" | "person" | "face")) => Some(Atom::Person(lower)),
        (_, Some("d" | "desc" | "caption")) => Some(Atom::Caption(lower)),
        (_, Some("loc" | "location" | "place")) => Some(Atom::Location(lower)),
        (_, Some("file" | "dir" | "path")) => Some(Atom::Path(lower)),
        (_, Some("faces")) => parse_face_count(&lower).map(Atom::Faces),
        (_, Some("month")) => parse_month_range(&lower, true).map(Atom::Months),
        (_, Some("date" | "when" | "year")) => parse_date_range(&lower, true)
            .map(Atom::Date)
            .or_else(|| parse_month_range(&lower, false).map(Atom::Months)),
        (_, Some("time")) => parse_time_range(&lower, true).map(Atom::Time),
        (_, Some(key @ ("near" | "area"))) => GeoArea::parse(key, &lower).map(Atom::Geo),
        _ => {
            if !quoted {
                if lower == "tagged" {
                    return Some(Atom::Tagged(true));
                }
                if lower == "untagged" {
                    return Some(Atom::Tagged(false));
                }
                if let Some(tr) = parse_time_range(&lower, false) {
                    return Some(Atom::Time(tr));
                }
                if let Some(dr) = parse_date_range(&lower, false) {
                    return Some(Atom::Date(dr));
                }
                if let Some(mr) = parse_bare_month_or_range(&lower) {
                    return Some(Atom::Months(mr));
                }
            }
            Some(Atom::Any(lower))
        }
    }
}

// ── date & time parsing ──────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DateSpan {
    start: i64,
    end: i64,
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's Gregorian calendar → Unix days fallback.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let d = i64::from(d);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn local_ts(y: i32, m: u32, d: u32, hh: i32, mm: i32, ss: i32) -> i64 {
    if let Ok(dt) = glib::DateTime::from_local(y, m as i32, d as i32, hh, mm, ss as f64) {
        return dt.to_unix();
    }
    days_from_civil(y, m, d) * 86_400 + i64::from(hh) * 3_600 + i64::from(mm) * 60 + i64::from(ss)
}

fn span_year(y: i32) -> DateSpan {
    DateSpan { start: local_ts(y, 1, 1, 0, 0, 0), end: local_ts(y, 12, 31, 23, 59, 59) }
}

fn span_month(y: i32, m: u32) -> DateSpan {
    let last = days_in_month(y, m);
    DateSpan { start: local_ts(y, m, 1, 0, 0, 0), end: local_ts(y, m, last, 23, 59, 59) }
}

fn span_day(y: i32, m: u32, d: u32) -> DateSpan {
    DateSpan { start: local_ts(y, m, d, 0, 0, 0), end: local_ts(y, m, d, 23, 59, 59) }
}

fn parse_year(s: &str, allow_short: bool) -> Option<i32> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match s.len() {
        4 => s.parse::<i32>().ok().filter(|y| (1900..=2099).contains(y)),
        2 if allow_short => {
            let yy = s.parse::<i32>().ok()?;
            Some(if yy <= 39 { 2000 + yy } else { 1900 + yy })
        }
        _ => None,
    }
}

fn parse_u32_digits(s: &str, min_len: usize, max_len: usize) -> Option<u32> {
    if !(min_len..=max_len).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse a single date atom into its inclusive `[start, end]` Unix timestamp span.
/// Supports:
/// - `YYYY` (and `YY` when `allow_short_year` is true)
/// - `YYYY-MM`, `YYYY.MM`, `YYYY/MM`
/// - `YYYY-MM-DD`, `YYYY.MM.DD`, `YYYY/MM/DD`
/// - `MM.YY`, `MM.YYYY`, `MM/YY`, `MM/YYYY` (e.g. `04.26`, `4.2026`)
/// - `DD.MM.YY`, `DD.MM.YYYY`, `DD/MM/YY`, `DD/MM/YYYY` (e.g. `15.04.26`)
fn parse_date_point(s: &str, allow_short_year: bool) -> Option<DateSpan> {
    if s.is_empty() {
        return None;
    }
    // Plain year
    if let Some(y) = parse_year(s, allow_short_year) {
        return Some(span_year(y));
    }
    // Dot or slash separated: YYYY.MM(.DD), MM.YY(YY), DD.MM.YY(YY)
    for sep in ['.', '/'] {
        if s.contains(sep) {
            let parts: Vec<&str> = s.split(sep).collect();
            if parts.len() == 2 {
                // YYYY.MM
                if parts[0].len() == 4 {
                    if let (Some(y), Some(m)) = (parse_year(parts[0], false), parse_u32_digits(parts[1], 1, 2)) {
                        if (1..=12).contains(&m) {
                            return Some(span_month(y, m));
                        }
                    }
                }
                // MM.YY or MM.YYYY
                if let (Some(m), Some(y)) = (parse_u32_digits(parts[0], 1, 2), parse_year(parts[1], true)) {
                    if (1..=12).contains(&m) {
                        return Some(span_month(y, m));
                    }
                }
            } else if parts.len() == 3 {
                // YYYY.MM.DD
                if parts[0].len() == 4 {
                    if let (Some(y), Some(m), Some(d)) = (
                        parse_year(parts[0], false),
                        parse_u32_digits(parts[1], 1, 2),
                        parse_u32_digits(parts[2], 1, 2),
                    ) {
                        if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                            return Some(span_day(y, m, d));
                        }
                    }
                }
                // DD.MM.YY or DD.MM.YYYY
                if let (Some(d), Some(m), Some(y)) = (
                    parse_u32_digits(parts[0], 1, 2),
                    parse_u32_digits(parts[1], 1, 2),
                    parse_year(parts[2], true),
                ) {
                    if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                        return Some(span_day(y, m, d));
                    }
                }
            }
            return None;
        }
    }
    // Hyphen-separated ISO single date: YYYY-MM or YYYY-MM-DD
    if s.contains('-') {
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() == 2 && parts[0].len() == 4 {
            if let (Some(y), Some(m)) = (parse_year(parts[0], false), parse_u32_digits(parts[1], 1, 2)) {
                if (1..=12).contains(&m) {
                    return Some(span_month(y, m));
                }
            }
        } else if parts.len() == 3 && parts[0].len() == 4 {
            if let (Some(y), Some(m), Some(d)) = (
                parse_year(parts[0], false),
                parse_u32_digits(parts[1], 1, 2),
                parse_u32_digits(parts[2], 1, 2),
            ) {
                if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                    return Some(span_day(y, m, d));
                }
            }
        }
    }
    None
}

fn parse_relative_date(s: &str) -> Option<DateRange> {
    let now = glib::DateTime::now_local().ok()?;
    let y = now.year();
    let m = now.month() as u32;
    let d = now.day_of_month() as u32;
    match s {
        "today" => {
            let sp = span_day(y, m, d);
            Some(DateRange { start: Some(sp.start), end: Some(sp.end) })
        }
        "yesterday" => {
            let yest = now.add_days(-1).ok()?;
            let sp = span_day(yest.year(), yest.month() as u32, yest.day_of_month() as u32);
            Some(DateRange { start: Some(sp.start), end: Some(sp.end) })
        }
        "this-year" | "thisyear" => {
            let sp = span_year(y);
            Some(DateRange { start: Some(sp.start), end: Some(sp.end) })
        }
        "last-year" | "lastyear" => {
            let sp = span_year(y - 1);
            Some(DateRange { start: Some(sp.start), end: Some(sp.end) })
        }
        _ => {
            // `7d`, `30d`, `3m`, `1y` when prefixed with `date:`
            let (num, unit) = s.split_at(s.len().saturating_sub(1));
            let n: i32 = num.parse().ok().filter(|&n| n > 0)?;
            let since = match unit {
                "d" => now.add_days(-n).ok()?,
                "w" => now.add_weeks(-n).ok()?,
                "m" => now.add_months(-n).ok()?,
                "y" => now.add_years(-n).ok()?,
                _ => return None,
            };
            Some(DateRange { start: Some(since.to_unix()), end: None })
        }
    }
}

fn parse_date_range(text: &str, explicit: bool) -> Option<DateRange> {
    if text.is_empty() {
        return None;
    }
    if explicit {
        if let Some(rel) = parse_relative_date(text) {
            return Some(rel);
        }
    }
    // Open-ended comparisons: `>=`, `<=`, `>`, `<`, trailing `+`
    if let Some(rest) = text.strip_prefix(">=") {
        let sp = parse_date_point(rest, true)?;
        return Some(DateRange { start: Some(sp.start), end: None });
    }
    if let Some(rest) = text.strip_prefix("<=") {
        let sp = parse_date_point(rest, true)?;
        return Some(DateRange { start: None, end: Some(sp.end) });
    }
    if let Some(rest) = text.strip_prefix('>') {
        let sp = parse_date_point(rest, true)?;
        return Some(DateRange { start: Some(sp.end.saturating_add(1)), end: None });
    }
    if let Some(rest) = text.strip_prefix('<') {
        let sp = parse_date_point(rest, true)?;
        return Some(DateRange { start: None, end: Some(sp.start.saturating_sub(1)) });
    }
    if let Some(rest) = text.strip_suffix('+') {
        let sp = parse_date_point(rest, true)?;
        return Some(DateRange { start: Some(sp.start), end: None });
    }
    // Unambiguous `..` range: `22..26`, `2026-04..2027-03`, `2024..`, `..2022`
    if let Some((a, b)) = text.split_once("..") {
        let lo = if a.is_empty() { None } else { Some(parse_date_point(a, true)?) };
        let hi = if b.is_empty() { None } else { Some(parse_date_point(b, true)?) };
        if lo.is_none() && hi.is_none() {
            return None;
        }
        if let (Some(l), Some(h)) = (lo, hi) {
            if l.start > h.end {
                return None;
            }
        }
        return Some(DateRange { start: lo.map(|s| s.start), end: hi.map(|s| s.end) });
    }
    // Single date (checked before `-` split so `2026-04` and `2026-04-15` stay single dates)
    if let Some(sp) = parse_date_point(text, explicit) {
        return Some(DateRange { start: Some(sp.start), end: Some(sp.end) });
    }
    // Live-typing open range: `22-`, `2024-`, `04.26-`
    if let Some(left) = text.strip_suffix('-') {
        if let Some(sp) = parse_date_point(left, true) {
            return Some(DateRange { start: Some(sp.start), end: None });
        }
    }
    // Hyphen range: try every `-` split position (`22-26`, `04.26-03.27`, `2026-04-2027-03`, etc.)
    for (idx, _) in text.match_indices('-') {
        if idx == 0 || idx + 1 >= text.len() {
            continue;
        }
        let a = &text[..idx];
        let b = &text[idx + 1..];
        if let (Some(lo), Some(hi)) = (parse_date_point(a, true), parse_date_point(b, true)) {
            if lo.start <= hi.end {
                return Some(DateRange { start: Some(lo.start), end: Some(hi.end) });
            }
        }
    }
    None
}

fn parse_clock_point(s: &str, allow_bare_hour: bool) -> Option<(u16, u16)> {
    if let Some((hh, mm)) = s.split_once(':') {
        let h = parse_u32_digits(hh, 1, 2)?;
        let m = parse_u32_digits(mm, 2, 2)?;
        if h <= 23 && m <= 59 {
            let mins = (h * 60 + m) as u16;
            return Some((mins, mins));
        }
        return None;
    }
    if allow_bare_hour {
        let h = parse_u32_digits(s, 1, 2)?;
        if h <= 23 {
            return Some(((h * 60) as u16, (h * 60 + 59) as u16));
        }
    }
    None
}

fn parse_time_range(text: &str, explicit: bool) -> Option<TimeRange> {
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix(">=") {
        let (lo, _) = parse_clock_point(rest, explicit)?;
        return Some(TimeRange { start: lo, end: 23 * 60 + 59 });
    }
    if let Some(rest) = text.strip_prefix("<=") {
        let (_, hi) = parse_clock_point(rest, explicit)?;
        return Some(TimeRange { start: 0, end: hi });
    }
    if let Some(rest) = text.strip_prefix('>') {
        let (_, hi) = parse_clock_point(rest, explicit)?;
        return Some(TimeRange { start: (hi + 1).min(23 * 60 + 59), end: 23 * 60 + 59 });
    }
    if let Some(rest) = text.strip_prefix('<') {
        let (lo, _) = parse_clock_point(rest, explicit)?;
        return Some(TimeRange { start: 0, end: lo.saturating_sub(1) });
    }
    if let Some((a, b)) = text.split_once("..").or_else(|| text.split_once('-')) {
        let (lo, _) = parse_clock_point(a, explicit)?;
        let (_, hi) = parse_clock_point(b, explicit)?;
        return Some(TimeRange { start: lo, end: hi });
    }
    if explicit {
        let (lo, hi) = parse_clock_point(text, true)?;
        return Some(TimeRange { start: lo, end: hi });
    }
    None
}

/// Fallback date inference for unindexed files without `mtime` in SQLite.
/// Extracts `YYYY-MM-DD`, `YYYYMMDD`, or a `/YYYY/` folder component from `path_lower`.
fn infer_date_bounds_from_path(path_lower: &str) -> Option<(i64, i64)> {
    let bytes = path_lower.as_bytes();
    let is_sep = |b: u8| !b.is_ascii_digit();
    // Look for `YYYY-MM-DD` / `YYYY_MM_DD` / `YYYYMMDD` in filename first, then full path.
    let mut best_year: Option<i32> = None;
    for i in 0..bytes.len() {
        if i > 0 && !is_sep(bytes[i - 1]) {
            continue;
        }
        if i + 4 <= bytes.len() && bytes[i..i + 4].iter().all(u8::is_ascii_digit) {
            let y: i32 = path_lower[i..i + 4].parse().ok()?;
            if !(1900..=2099).contains(&y) {
                continue;
            }
            // `YYYYMMDD`
            if i + 8 <= bytes.len()
                && bytes[i + 4..i + 8].iter().all(u8::is_ascii_digit)
                && (i + 8 == bytes.len() || is_sep(bytes[i + 8]))
            {
                let m: u32 = path_lower[i + 4..i + 6].parse().ok()?;
                let d: u32 = path_lower[i + 6..i + 8].parse().ok()?;
                if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                    let sp = span_day(y, m, d);
                    return Some((sp.start, sp.end));
                }
            }
            // `YYYY-MM-DD` or `YYYY_MM_DD`
            if i + 10 <= bytes.len()
                && matches!(bytes[i + 4], b'-' | b'_' | b'.')
                && bytes[i + 5..i + 7].iter().all(u8::is_ascii_digit)
                && bytes[i + 7] == bytes[i + 4]
                && bytes[i + 8..i + 10].iter().all(u8::is_ascii_digit)
                && (i + 10 == bytes.len() || is_sep(bytes[i + 10]))
            {
                let m: u32 = path_lower[i + 5..i + 7].parse().ok()?;
                let d: u32 = path_lower[i + 8..i + 10].parse().ok()?;
                if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                    let sp = span_day(y, m, d);
                    return Some((sp.start, sp.end));
                }
            }
            if i + 4 == bytes.len() || is_sep(bytes[i + 4]) {
                best_year = Some(y);
            }
        }
    }
    best_year.map(|y| {
        let sp = span_year(y);
        (sp.start, sp.end)
    })
}

fn parse_computed_tag(s: &str) -> Option<ComputedTag> {
    match s {
        "solo" => Some(ComputedTag::Faces(FaceCount::Exact(1))),
        "duo" => Some(ComputedTag::Faces(FaceCount::Exact(2))),
        "group" => Some(ComputedTag::Faces(FaceCount::AtLeast(3))),
        "nofaces" => Some(ComputedTag::Faces(FaceCount::Exact(0))),
        "spring" | "frühling" | "fruehling" => Some(ComputedTag::Months(MonthRange { start: 3, end: 5 })),
        "summer" | "sommer" => Some(ComputedTag::Months(MonthRange { start: 6, end: 8 })),
        "autumn" | "fall" | "herbst" => Some(ComputedTag::Months(MonthRange { start: 9, end: 11 })),
        "winter" => Some(ComputedTag::Months(MonthRange { start: 12, end: 2 })),
        "morning" => Some(ComputedTag::Time(TimeRange { start: 5 * 60, end: 11 * 60 + 59 })),
        "afternoon" => Some(ComputedTag::Time(TimeRange { start: 12 * 60, end: 17 * 60 + 59 })),
        "evening" => Some(ComputedTag::Time(TimeRange { start: 18 * 60, end: 21 * 60 + 59 })),
        "night" => Some(ComputedTag::Time(TimeRange { start: 22 * 60, end: 4 * 60 + 59 })),
        _ => parse_month_range(s, false).map(ComputedTag::Months),
    }
}

fn parse_month_name(s: &str, allow_numeric: bool) -> Option<u8> {
    match s {
        "jan" | "january" | "januar" => Some(1),
        "feb" | "february" | "februar" => Some(2),
        "mar" | "march" | "märz" | "maerz" | "mär" => Some(3),
        "apr" | "april" => Some(4),
        "may" | "mai" => Some(5),
        "jun" | "june" | "juni" => Some(6),
        "jul" | "july" | "juli" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" | "okt" | "oktober" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" | "dez" | "dezember" => Some(12),
        _ if allow_numeric => parse_u32_digits(s, 1, 2).filter(|m| (1..=12).contains(m)).map(|m| m as u8),
        _ => None,
    }
}

fn parse_season_range(s: &str) -> Option<MonthRange> {
    match s {
        "spring" | "frühling" | "fruehling" => Some(MonthRange { start: 3, end: 5 }),
        "summer" | "sommer" => Some(MonthRange { start: 6, end: 8 }),
        "autumn" | "fall" | "herbst" => Some(MonthRange { start: 9, end: 11 }),
        "winter" => Some(MonthRange { start: 12, end: 2 }),
        _ => None,
    }
}

fn parse_month_range(s: &str, allow_numeric: bool) -> Option<MonthRange> {
    if let Some(season) = parse_season_range(s) {
        return Some(season);
    }
    if let Some(m) = parse_month_name(s, allow_numeric) {
        return Some(MonthRange { start: m, end: m });
    }
    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let start = parse_month_name(a, allow_numeric)?;
        let end = parse_month_name(b, allow_numeric)?;
        return Some(MonthRange { start, end });
    }
    None
}

/// Unambiguous bare month names or month ranges (skips ambiguous English words like bare `may`/`march`).
fn parse_bare_month_or_range(s: &str) -> Option<MonthRange> {
    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let start = parse_month_name(a, false)?;
        let end = parse_month_name(b, false)?;
        return Some(MonthRange { start, end });
    }
    let m = match s {
        "january" | "januar" => 1,
        "february" | "februar" => 2,
        "märz" | "maerz" => 3,
        "april" => 4,
        "mai" => 5,
        "june" | "juni" => 6,
        "july" | "juli" => 7,
        "august" => 8,
        "september" => 9,
        "october" | "oktober" => 10,
        "november" => 11,
        "december" | "dezember" => 12,
        _ => return None,
    };
    Some(MonthRange { start: m, end: m })
}

fn infer_month_from_path(path_lower: &str) -> Option<u8> {
    let bytes = path_lower.as_bytes();
    let is_sep = |b: u8| !b.is_ascii_digit();
    for i in 0..bytes.len() {
        if i > 0 && !is_sep(bytes[i - 1]) {
            continue;
        }
        if i + 4 <= bytes.len() && bytes[i..i + 4].iter().all(u8::is_ascii_digit) {
            let y: i32 = path_lower[i..i + 4].parse().ok()?;
            if !(1900..=2099).contains(&y) {
                continue;
            }
            if i + 8 <= bytes.len()
                && bytes[i + 4..i + 8].iter().all(u8::is_ascii_digit)
                && (i + 8 == bytes.len() || is_sep(bytes[i + 8]))
            {
                let m: u32 = path_lower[i + 4..i + 6].parse().ok()?;
                let d: u32 = path_lower[i + 6..i + 8].parse().ok()?;
                if (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                    return Some(m as u8);
                }
            }
            if i + 7 <= bytes.len()
                && matches!(bytes[i + 4], b'-' | b'_' | b'.')
                && bytes[i + 5..i + 7].iter().all(u8::is_ascii_digit)
                && (i + 7 == bytes.len() || is_sep(bytes[i + 7]))
            {
                let m: u32 = path_lower[i + 5..i + 7].parse().ok()?;
                if (1..=12).contains(&m) {
                    return Some(m as u8);
                }
            }
        }
    }
    None
}

fn parse_face_count(text: &str) -> Option<FaceCount> {
    if let Some(rest) = text.strip_suffix('+') {
        return rest.parse().ok().map(FaceCount::AtLeast);
    }
    if let Some(rest) = text.strip_prefix(">=") {
        return rest.parse().ok().map(FaceCount::AtLeast);
    }
    if let Some(rest) = text.strip_prefix("<=") {
        return rest.parse().ok().map(FaceCount::AtMost);
    }
    if let Some(rest) = text.strip_prefix('>') {
        return rest.parse::<usize>().ok().map(|n| FaceCount::AtLeast(n.saturating_add(1)));
    }
    if let Some(rest) = text.strip_prefix('<') {
        return rest.parse::<usize>().ok().map(|n| FaceCount::AtMost(n.saturating_sub(1)));
    }
    if let Some((a, b)) = text.split_once('-') {
        if let (Ok(lo), Ok(hi)) = (a.parse(), b.parse()) {
            return Some(FaceCount::Range(lo, hi));
        }
    }
    text.parse().ok().map(FaceCount::Exact)
}

// ── interactive completion helpers ───────────────────────────────────────

/// Interactive hint/offer when the active token in `/` is a date, range, month,
/// time, or bare 2-digit year (e.g. typing `26` offers `date:26` · `year 2026`).
pub fn date_suggestion(active: &str) -> Option<(String, String)> {
    let raw = active.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    // Bare 2-digit number (e.g. `26`) → offer explicit `date:26` so user can Tab-accept year 2026.
    if lower.len() == 2 && lower.bytes().all(|b| b.is_ascii_digit()) {
        let y = parse_year(&lower, true)?;
        return Some((format!("date:{lower}"), format!("year {y} (Tab)")));
    }
    // Check explicit `date:`/`when:`/`year:`/`month:`/`time:` or bare date/range/month/time.
    let (explicit_date, date_body) = if let Some(rest) = lower
        .strip_prefix("date:")
        .or_else(|| lower.strip_prefix("when:"))
        .or_else(|| lower.strip_prefix("year:"))
    {
        (true, rest)
    } else {
        (false, lower.as_str())
    };
    if let Some(dr) = parse_date_range(date_body, explicit_date) {
        let fmt = |ts: i64| {
            glib::DateTime::from_unix_local(ts)
                .ok()
                .and_then(|dt| dt.format("%Y-%m-%d").ok())
                .map_or_else(|| ts.to_string(), |s| s.to_string())
        };
        let desc = match (dr.start, dr.end) {
            (Some(a), Some(b)) => {
                let (fa, fb) = (fmt(a), fmt(b));
                if fa == fb { format!("date filter: {fa}") } else { format!("date filter: {fa} … {fb}") }
            }
            (Some(a), None) => format!("date filter: from {}", fmt(a)),
            (None, Some(b)) => format!("date filter: up to {}", fmt(b)),
            (None, None) => return None,
        };
        return Some((raw.to_string(), desc));
    }
    if let Some(rest) = lower.strip_prefix("month:") {
        if let Some(mr) = parse_month_range(rest, true) {
            return Some((raw.to_string(), format_month_hint(mr)));
        }
    }
    if let Some(mr) = parse_bare_month_or_range(&lower) {
        return Some((raw.to_string(), format_month_hint(mr)));
    }
    let (explicit_time, time_body) = match lower.strip_prefix("time:") {
        Some(rest) => (true, rest),
        None => (false, lower.as_str()),
    };
    if let Some(tr) = parse_time_range(time_body, explicit_time) {
        let desc = format!(
            "time filter: {:02}:{:02} … {:02}:{:02}",
            tr.start / 60,
            tr.start % 60,
            tr.end / 60,
            tr.end % 60
        );
        return Some((raw.to_string(), desc));
    }
    None
}

fn format_month_hint(mr: MonthRange) -> String {
    const NAMES: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let a = NAMES[(mr.start.clamp(1, 12) - 1) as usize];
    let b = NAMES[(mr.end.clamp(1, 12) - 1) as usize];
    if mr.start == mr.end {
        format!("month filter: {a} (all years)")
    } else {
        format!("month filter: {a}–{b} (all years)")
    }
}

/// The active partial token at the end of `input`, as `(byte_start, token)`.
pub fn active_token(input: &str) -> (usize, &str) {
    let mut start = 0;
    let mut in_quotes = false;
    let mut prev: Option<char> = None;
    for (idx, c) in input.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            let leading_not = c == '-'
                && prev.is_none_or(|p| p.is_whitespace() || matches!(p, '(' | '|' | '&' | ',' | '!' | '-'));
            if c.is_whitespace() || matches!(c, '(' | ')' | '|' | '&' | ',' | '!') || leading_not {
                start = idx + c.len_utf8();
            }
        }
        prev = Some(c);
    }
    (start, &input[start..])
}

/// Format a facet token (`@person`, `#tag`, or `loc:place`), quoting if the name has spaces.
pub fn format_facet(sigil: char, name: &str) -> String {
    let needs_quote = name.chars().any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '|' | '&' | ','));
    let prefix = match sigil {
        'L' => "loc:",
        '@' => "@",
        '#' => "#",
        _ => "",
    };
    if needs_quote {
        format!("{prefix}\"{name}\"")
    } else {
        format!("{prefix}{name}")
    }
}

/// Insert `completion` into `input` at the active token position.
/// `as_or`: if true, connects with inline `,` / `|` so the user can OR terms effortlessly.
pub fn apply_completion(input: &str, completion: &str, as_or: bool) -> String {
    let (start, partial) = active_token(input);
    let prefix = &input[..start];
    if as_or {
        // If user already pressed space after an earlier term and now hits Shift+Tab
        // on a suggestion, join it with ` | ` instead of ANDing it.
        if partial.is_empty() && !prefix.trim().is_empty() {
            let trimmed = prefix.trim_end();
            if !trimmed.ends_with('|') && !trimmed.ends_with(',') && !trimmed.ends_with('(') {
                return format!("{trimmed} | {completion} ");
            }
        }
        format!("{prefix}{completion},")
    } else {
        format!("{prefix}{completion} ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geo_meta(lat: f64, lon: f64) -> ImageMeta {
        ImageMeta { coords: Some((lat, lon)), ..ImageMeta::default() }
    }

    #[test]
    fn geo_words_parse_match_and_round_trip() {
        let p = Path::new("/x.jpg");
        let berlin = geo_meta(52.52, 13.405);
        let potsdam = geo_meta(52.39, 13.06);
        let q = Query::parse("near:52.52/13.4/5km");
        assert!(q.matches(p, Some(&berlin)));
        assert!(!q.matches(p, Some(&potsdam)));
        assert!(!q.matches(p, Some(&ImageMeta::default())));
        let q = Query::parse("area:52.3/13.0/52.6/13.5 #lake");
        assert!(!q.matches(p, Some(&potsdam)), "tag must still apply");
        let tagged = ImageMeta { tags: vec!["lake".into()], ..potsdam.clone() };
        assert!(q.matches(p, Some(&tagged)));
        let rio = geo_meta(-22.95, -43.21);
        assert!(Query::parse("area:-23.1/-43.5/-22.8/-43.1").matches(p, Some(&rio)));
        let area = GeoArea::bbox(-23.1, -43.5, -22.8, -43.1);
        assert_eq!(area.token(), "area:-23.1/-43.5/-22.8/-43.1");
        assert_eq!(GeoArea::near(52.5, 13.4, 3000.0).token(), "near:52.5/13.4/3km");
        assert_eq!(Query::parse(&area.token()).expr, Some(Expr::Atom(Atom::Geo(area))));
        // Swapping the area keeps the rest of the filter.
        let q = Query::parse("@jonas near:1/2/3km").with_geo(&area);
        assert_eq!(q.raw, "@jonas area:-23.1/-43.5/-22.8/-43.1");
        assert_eq!(q.without_geo().raw, "@jonas");
    }

    fn meta(people: &[&str], tags: &[&str], caption: &str, faces: usize) -> ImageMeta {
        ImageMeta {
            people: people.iter().map(|s| s.to_lowercase()).collect(),
            tags: tags.iter().map(|s| s.to_lowercase()).collect(),
            caption: caption.to_string(),
            caption_lower: caption.to_lowercase(),
            location: "Munich, Bavaria, Germany".into(),
            location_lower: "munich, bavaria, germany".into(),
            mtime: None,
            face_count: faces,
            faces: Vec::new(),
            coords: None,
        }
    }

    #[test]
    fn boolean_precedence_and_comma_or() {
        let p = Path::new("/pics/holiday/IMG_001.jpg");
        let m1 = meta(&["Alice", "Bob"], &["beach", "sunset"], "Two friends smiling on sand", 2);
        let m2 = meta(&["Alice"], &["mountain", "snow"], "Solo hike in winter", 1);
        let m3 = meta(&["Charlie"], &["beach"], "Empty shore", 1);

        // Space = AND
        let q = Query::parse("@alice #beach");
        assert!(q.matches(p, Some(&m1)));
        assert!(!q.matches(p, Some(&m2)));
        assert!(!q.matches(p, Some(&m3)));

        // Inline comma-OR carries qualifier and binds tighter than AND
        let q = Query::parse("@alice,charlie #beach");
        assert!(q.matches(p, Some(&m1)));
        assert!(!q.matches(p, Some(&m2)));
        assert!(q.matches(p, Some(&m3)));

        // Pipe OR binds looser than space-AND
        let q = Query::parse("@alice #snow | @charlie #beach");
        assert!(!q.matches(p, Some(&m1)));
        assert!(q.matches(p, Some(&m2)));
        assert!(q.matches(p, Some(&m3)));

        // Parentheses + NOT
        let q = Query::parse("(@alice | @charlie) -@bob");
        assert!(!q.matches(p, Some(&m1)));
        assert!(q.matches(p, Some(&m2)));
        assert!(q.matches(p, Some(&m3)));
    }

    #[test]
    fn field_qualifiers_and_face_counts() {
        let p = Path::new("/pics/alps/DSC_12.jpg");
        let m = meta(&["Anna Marie"], &["golden hour"], "Hiking above the clouds", 2);

        assert!(Query::parse(r#"@"anna marie""#).matches(p, Some(&m)));
        assert!(Query::parse(r#"#"golden hour""#).matches(p, Some(&m)));
        assert!(Query::parse("d:clouds").matches(p, Some(&m)));
        assert!(!Query::parse("d:beach").matches(p, Some(&m)));
        assert!(Query::parse("loc:munich").matches(p, Some(&m)));
        assert!(Query::parse("loc:germany").matches(p, Some(&m)));
        assert!(!Query::parse("loc:italy").matches(p, Some(&m)));
        assert!(Query::parse("bavaria").matches(p, Some(&m)));
        assert!(Query::parse("dir:alps").matches(p, Some(&m)));
        assert!(Query::parse("faces:2").matches(p, Some(&m)));
        assert!(Query::parse("faces:2+").matches(p, Some(&m)));
        assert!(!Query::parse("faces:1").matches(p, Some(&m)));
        assert!(Query::parse("faces:1-3").matches(p, Some(&m)));
        assert!(Query::parse("tagged").matches(p, Some(&m)));
        assert!(Query::parse("untagged").matches(p, None));
        assert!(!Query::parse("tagged").matches(p, None));
        // Bare words fall back to file path even without AI metadata
        assert!(Query::parse("alps dsc").matches(p, None));
    }

    #[test]
    fn incomplete_queries_do_not_drop_matches() {
        let p = Path::new("/pics/a.jpg");
        let m = meta(&["Alice"], &["beach"], "", 1);
        assert!(Query::parse("@alice |").matches(p, Some(&m)));
        assert!(Query::parse("(@alice").matches(p, Some(&m)));
        assert!(Query::parse("@alice -").matches(p, Some(&m)));
        assert!(Query::parse("").matches(p, None));
    }

    #[test]
    fn completion_helpers() {
        assert_eq!(active_token("@alice #be"), (7, "#be"));
        assert_eq!(active_token("@alice,"), (7, ""));
        assert_eq!(active_token("@alice -blur"), (8, "blur"));
        assert_eq!(active_token("@jonas 22-26"), (7, "22-26"));
        assert_eq!(active_token("@jonas 04.26-03.27"), (7, "04.26-03.27"));
        assert_eq!(date_suggestion("26").map(|(t, _)| t), Some("date:26".into()));
        assert!(date_suggestion("2026").is_some_and(|(_, d)| d.contains("2026-01-01")));
        assert!(date_suggestion("04.26-03.27").is_some_and(|(_, d)| d.contains("2026-04-01") && d.contains("2027-03-31")));
        assert_eq!(apply_completion("@al", "@alice", false), "@alice ");
        assert_eq!(apply_completion("@al", "@alice", true), "@alice,");
        assert_eq!(apply_completion("@alice ", "@bob", true), "@alice | @bob ");
        assert_eq!(format_facet('@', "anna marie"), "@\"anna marie\"");
        assert_eq!(format_facet('#', "sunset"), "#sunset");
    }

    #[test]
    fn date_and_time_ranges() {
        let p = Path::new("/pics/IMG_0001.jpg");
        let with_date = |y: i32, m: u32, d: u32, hh: i32, mm: i32| {
            let mut im = meta(&["Jonas"], &["beach"], "", 1);
            im.mtime = Some(local_ts(y, m, d, hh, mm, 0));
            im
        };

        let m_2021 = with_date(2021, 11, 15, 14, 0);
        let m_2022 = with_date(2022, 6, 1, 19, 30);
        let m_2026_mar = with_date(2026, 3, 20, 10, 0);
        let m_2026_apr = with_date(2026, 4, 15, 21, 15);
        let m_2027_mar = with_date(2027, 3, 31, 23, 0);
        let m_2027_apr = with_date(2027, 4, 1, 1, 30);

        // User examples: `jonas 22-26` and `04.26-03.27`
        let q = Query::parse("jonas 22-26");
        assert!(!q.matches(p, Some(&m_2021)));
        assert!(q.matches(p, Some(&m_2022)));
        assert!(q.matches(p, Some(&m_2026_apr)));
        assert!(!q.matches(p, Some(&m_2027_mar)));

        let q = Query::parse("@jonas 04.26-03.27");
        assert!(!q.matches(p, Some(&m_2026_mar)));
        assert!(q.matches(p, Some(&m_2026_apr)));
        assert!(q.matches(p, Some(&m_2027_mar)));
        assert!(!q.matches(p, Some(&m_2027_apr)));

        // Single years, months, days, ISO & EU formats
        assert!(Query::parse("2026").matches(p, Some(&m_2026_apr)));
        assert!(!Query::parse("2026").matches(p, Some(&m_2022)));
        assert!(Query::parse("04.26").matches(p, Some(&m_2026_apr)));
        assert!(!Query::parse("04.26").matches(p, Some(&m_2026_mar)));
        assert!(Query::parse("2026-04").matches(p, Some(&m_2026_apr)));
        assert!(Query::parse("15.04.26").matches(p, Some(&m_2026_apr)));
        assert!(Query::parse("2026-04-15").matches(p, Some(&m_2026_apr)));
        assert!(Query::parse("2026-04-2027-03").matches(p, Some(&m_2027_mar)));
        assert!(Query::parse("2026-04..2027-03").matches(p, Some(&m_2026_apr)));
        assert!(Query::parse(">=2026").matches(p, Some(&m_2027_mar)));
        assert!(!Query::parse(">=2026").matches(p, Some(&m_2022)));
        assert!(Query::parse("<2022").matches(p, Some(&m_2021)));
        assert!(!Query::parse("<2022").matches(p, Some(&m_2022)));
        assert!(Query::parse("22-").matches(p, Some(&m_2026_apr))); // live typing open range
        assert!(Query::parse("date:22").matches(p, Some(&m_2022)));
        assert!(Query::parse("-2022").matches(p, Some(&m_2026_apr)));
        assert!(!Query::parse("-2022").matches(p, Some(&m_2022)));

        // Time-of-day ranges (including wraparound night range)
        let evening = Query::parse("18:00-22:00");
        assert!(evening.matches(p, Some(&m_2022)));
        assert!(evening.matches(p, Some(&m_2026_apr)));
        assert!(!evening.matches(p, Some(&m_2026_mar)));

        let night = Query::parse("22:00-03:00");
        assert!(night.matches(p, Some(&m_2027_mar)));
        assert!(night.matches(p, Some(&m_2027_apr)));
        assert!(!night.matches(p, Some(&m_2022)));

        // Unindexed path fallback
        assert!(Query::parse("22-26").matches(Path::new("/Bilder/2024/IMG_20240512_1000.jpg"), None));
        assert!(!Query::parse("22-26").matches(Path::new("/Bilder/2019/IMG_20190512_1000.jpg"), None));
    }

    #[test]
    fn virtual_tags_and_recurring_months() {
        let p = Path::new("/pics/IMG_0001.jpg");
        let shot = |faces: usize, y: i32, m: u32, d: u32, hh: i32| {
            let mut im = meta(&["Jonas"], &["beach"], "", faces);
            im.mtime = Some(local_ts(y, m, d, hh, 15, 0));
            im
        };

        let solo_jan = shot(1, 2023, 1, 10, 9);
        let duo_jul = shot(2, 2025, 7, 20, 19);
        let group_dec = shot(4, 2022, 12, 24, 23);
        let empty_oct = shot(0, 2026, 10, 5, 14);

        // Hardcoded face-count tags
        assert!(Query::parse("@jonas #solo").matches(p, Some(&solo_jan)));
        assert!(!Query::parse("@jonas #solo").matches(p, Some(&duo_jul)));
        assert!(Query::parse("#duo").matches(p, Some(&duo_jul)));
        assert!(Query::parse("#group").matches(p, Some(&group_dec)));
        assert!(Query::parse("#nofaces").matches(p, Some(&empty_oct)));
        assert!(Query::parse("#solo,duo").matches(p, Some(&solo_jan)));
        assert!(Query::parse("#solo,duo").matches(p, Some(&duo_jul)));
        assert!(!Query::parse("#solo,duo").matches(p, Some(&group_dec)));

        // Recurring months (EN + DE + ranges) across years
        assert!(Query::parse("january").matches(p, Some(&solo_jan)));
        assert!(Query::parse("januar").matches(p, Some(&solo_jan)));
        assert!(Query::parse("#jan").matches(p, Some(&solo_jan)));
        assert!(Query::parse("month:1").matches(p, Some(&solo_jan)));
        assert!(!Query::parse("january").matches(p, Some(&duo_jul)));
        assert!(Query::parse("dec-feb").matches(p, Some(&solo_jan)));
        assert!(Query::parse("dec-feb").matches(p, Some(&group_dec)));
        assert!(!Query::parse("dec-feb").matches(p, Some(&duo_jul)));
        assert!(Query::parse("month:12-2").matches(p, Some(&solo_jan)));

        // Seasons & time-of-day tags
        assert!(Query::parse("#winter").matches(p, Some(&solo_jan)));
        assert!(Query::parse("#winter").matches(p, Some(&group_dec)));
        assert!(Query::parse("#summer").matches(p, Some(&duo_jul)));
        assert!(Query::parse("#autumn").matches(p, Some(&empty_oct)));
        assert!(Query::parse("#morning").matches(p, Some(&solo_jan)));
        assert!(Query::parse("#evening").matches(p, Some(&duo_jul)));
        assert!(Query::parse("#night").matches(p, Some(&group_dec)));
        assert!(Query::parse("#afternoon").matches(p, Some(&empty_oct)));

        // Composed with year range
        assert!(Query::parse("@jonas #solo #jan 22-26").matches(p, Some(&solo_jan)));
        assert!(!Query::parse("@jonas #solo #jan 24-26").matches(p, Some(&solo_jan)));
    }
}
