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

use crate::meta::ImageMeta;

#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Atom {
    /// Matches across people, tags, caption, and file path.
    Any(String),
    /// `@alice`, `p:alice`, `person:alice`, `face:alice`
    Person(String),
    /// `#sunset`, `t:sunset`, `tag:sunset`
    Tag(String),
    /// `d:smiling`, `desc:smiling`, `caption:smiling`
    Caption(String),
    /// `loc:munich`, `location:italy`, `place:bavaria`
    Location(String),
    /// `file:IMG_`, `dir:alps`, `path:2026`
    Path(String),
    /// `faces:0`, `faces:1`, `faces:2+`, `faces:1-3`, `faces:<=2`, `faces:>=2`
    Faces(FaceCount),
    /// `tagged` (has any AI metadata row) / `untagged`
    Tagged(bool),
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
        Atom::Caption(needle) => meta.is_some_and(|m| m.caption_lower.contains(needle)),
        Atom::Location(needle) => meta.is_some_and(|m| m.location_lower.contains(needle)),
        Atom::Path(needle) => path_lower.contains(needle),
        Atom::Faces(range) => meta.is_some_and(|m| range.matches(m.face_count)),
        Atom::Tagged(want) => meta.is_some() == *want,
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
        (Some('#'), _) => Some(Atom::Tag(lower)),
        (_, Some("p" | "person" | "face")) => Some(Atom::Person(lower)),
        (_, Some("t" | "tag")) => Some(Atom::Tag(lower)),
        (_, Some("d" | "desc" | "caption")) => Some(Atom::Caption(lower)),
        (_, Some("loc" | "location" | "place")) => Some(Atom::Location(lower)),
        (_, Some("file" | "dir" | "path")) => Some(Atom::Path(lower)),
        (_, Some("faces")) => parse_face_count(&lower).map(Atom::Faces),
        _ => {
            if !quoted {
                if lower == "tagged" {
                    return Some(Atom::Tagged(true));
                }
                if lower == "untagged" {
                    return Some(Atom::Tagged(false));
                }
            }
            Some(Atom::Any(lower))
        }
    }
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

/// The active partial token at the end of `input`, as `(byte_start, token)`.
pub fn active_token(input: &str) -> (usize, &str) {
    let mut start = 0;
    let mut in_quotes = false;
    for (idx, c) in input.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && (c.is_whitespace() || matches!(c, '(' | ')' | '|' | '&' | ',' | '-' | '!')) {
            start = idx + c.len_utf8();
        }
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
        assert_eq!(apply_completion("@al", "@alice", false), "@alice ");
        assert_eq!(apply_completion("@al", "@alice", true), "@alice,");
        assert_eq!(apply_completion("@alice ", "@bob", true), "@alice | @bob ");
        assert_eq!(format_facet('@', "anna marie"), "@\"anna marie\"");
        assert_eq!(format_facet('#', "sunset"), "#sunset");
    }
}
