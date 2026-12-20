//! SCIM 2.0 filter expression parser and PATCH value-path parser (RFC 7644).
//!
//! Supports `eq` comparisons joined with `and` (with optional parentheses and bracketed value
//! filters such as `emails[value eq "..."]` or `emails[type eq "work"].value eq "..."`), plus
//! PATCH paths such as `members[value eq "..."]`.

use rivet_core::{AccountId, GroupId};
use serde_json::Value;

use crate::scim::ScimError;

/// Maximum accepted length of a SCIM `filter` query parameter, in bytes.
const MAX_FILTER_LEN: usize = 2048;

/// Maximum number of `and`-joined comparison clauses allowed in one filter.
const MAX_FILTER_CLAUSES: usize = 16;

/// Maximum nesting depth of parentheses in a SCIM filter expression.
const MAX_FILTER_DEPTH: usize = 8;

/// Maximum accepted length of a PATCH `path` expression, in bytes.
const MAX_PATH_LEN: usize = 512;

/// One parsed comparison clause against a SCIM User resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UserFilterClause {
    /// Case-insensitive match on `userName`.
    UserName(String),
    /// Exact match on `externalId`.
    ExternalId(String),
    /// Exact match on `id` (`None` when the filter value is not a valid UUID, matching no rows).
    Id(Option<AccountId>),
    /// Case-insensitive match on `emails.value` (or `emails[value eq "..."]`).
    Email(String),
    /// Case-insensitive match on `displayName`.
    DisplayName(String),
    /// Match on `active`.
    Active(bool),
}

/// One parsed comparison clause against a SCIM Group resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GroupFilterClause {
    /// Case-insensitive match on `displayName`.
    DisplayName(String),
    /// Exact match on `externalId`.
    ExternalId(String),
    /// Exact match on `id` (`None` when the filter value is not a valid UUID, matching no rows).
    Id(Option<GroupId>),
}

/// A parsed literal value from a SCIM filter expression.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Literal {
    /// Double-quoted string literal (after JSON unescaping).
    Str(String),
    /// Unquoted boolean literal (`true` or `false`).
    Bool(bool),
}

/// A single raw `attribute eq literal` clause produced by the generic parser.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RawClause {
    /// Lowercased canonical attribute path (with any core schema URN prefix removed).
    attr: String,
    /// Optional sub-filter attribute inside brackets (for example `type` in `emails[type eq "work"].value`).
    bracket_attr: Option<String>,
    /// Optional sub-filter value inside brackets.
    bracket_value: Option<Literal>,
    /// Right-hand comparison literal.
    value: Literal,
}

/// Parses a SCIM boolean value, accepting both JSON booleans (`true`/`false`) and Microsoft Entra
/// ID's string-encoded booleans (`"True"`/`"False"`/`"true"`/`"false"`).
pub(crate) fn parse_scim_bool(value: &Value, field: &str) -> Result<bool, ScimError> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::String(s) if s.eq_ignore_ascii_case("true") => Ok(true),
        Value::String(s) if s.eq_ignore_ascii_case("false") => Ok(false),
        _ => Err(ScimError::invalid_value(format!("{field} must be true or false."))),
    }
}

/// Parses a SCIM `filter` query string for `GET /scim/v2/Users`.
pub(crate) fn parse_user_filter(raw: &str) -> Result<Vec<UserFilterClause>, ScimError> {
    let raw_clauses = parse_raw_clauses(raw)?;
    let mut out = Vec::with_capacity(raw_clauses.len());
    for clause in raw_clauses {
        let attr = strip_schema_prefix(&clause.attr);
        let mapped = match attr {
            "username" => UserFilterClause::UserName(expect_string(clause.value, "userName")?),
            "externalid" => UserFilterClause::ExternalId(expect_string(clause.value, "externalId")?),
            "id" => {
                let s = expect_string(clause.value, "id")?;
                UserFilterClause::Id(s.parse::<AccountId>().ok())
            }
            "emails.value" | "emails" => {
                if let Some(sub) = clause.bracket_attr.as_deref()
                    && !matches!(sub, "type" | "primary" | "value")
                {
                    return Err(ScimError::invalid_filter("Unsupported attribute in emails filter."));
                }
                UserFilterClause::Email(expect_string(clause.value, "emails.value")?)
            }
            "displayname" => UserFilterClause::DisplayName(expect_string(clause.value, "displayName")?),
            "active" => {
                let b = match clause.value {
                    Literal::Bool(b) => b,
                    Literal::Str(s) if s.eq_ignore_ascii_case("true") => true,
                    Literal::Str(s) if s.eq_ignore_ascii_case("false") => false,
                    Literal::Str(_) => return Err(ScimError::invalid_filter("active filter value must be true or false.")),
                };
                UserFilterClause::Active(b)
            }
            _ => return Err(ScimError::invalid_filter("Unsupported attribute in Users filter.")),
        };
        out.push(mapped);
    }
    Ok(out)
}

/// Parses a SCIM `filter` query string for `GET /scim/v2/Groups`.
pub(crate) fn parse_group_filter(raw: &str) -> Result<Vec<GroupFilterClause>, ScimError> {
    let raw_clauses = parse_raw_clauses(raw)?;
    let mut out = Vec::with_capacity(raw_clauses.len());
    for clause in raw_clauses {
        let attr = strip_schema_prefix(&clause.attr);
        let mapped = match attr {
            "displayname" => GroupFilterClause::DisplayName(expect_string(clause.value, "displayName")?),
            "externalid" => GroupFilterClause::ExternalId(expect_string(clause.value, "externalId")?),
            "id" => {
                let s = expect_string(clause.value, "id")?;
                GroupFilterClause::Id(s.parse::<GroupId>().ok())
            }
            _ => return Err(ScimError::invalid_filter("Unsupported attribute in Groups filter.")),
        };
        out.push(mapped);
    }
    Ok(out)
}

/// Parses a PATCH `path` targeting one member by value filter, such as
/// `members[value eq "019..."]` or `members[value eq '019...']`.
///
/// Returns `Ok(Some(value))` when `raw_path` is a valid `members[value eq "..."]` path, `Ok(None)`
/// when `raw_path` does not start with `members[`, and `Err` when `members[...]` is malformed.
pub(crate) fn parse_member_value_filter_path(raw_path: &str) -> Result<Option<String>, ScimError> {
    let trimmed = raw_path.trim();
    if trimmed.len() > MAX_PATH_LEN {
        return Err(ScimError::invalid_path("PATCH path is too long."));
    }
    let lowered = strip_schema_prefix(&trimmed.to_ascii_lowercase()).to_owned();
    if !lowered.starts_with("members[") {
        return Ok(None);
    }
    // Locate the bracket segment on the original trimmed string so UUID casing stays intact.
    let Some(open) = trimmed.find('[') else {
        return Ok(None);
    };
    let rest = trimmed.get(open + 1..).ok_or_else(|| ScimError::invalid_path("Invalid members PATCH path."))?;
    let Some(close) = rest.rfind(']') else {
        return Err(ScimError::invalid_path("Unclosed '[' in members PATCH path."));
    };
    if !rest.get(close + 1..).is_some_and(|tail| tail.trim().is_empty()) {
        return Err(ScimError::invalid_path("Unsupported trailing segment after members[...] filter."));
    }
    let inner = rest.get(..close).ok_or_else(|| ScimError::invalid_path("Invalid members PATCH path."))?.trim();
    let mut parser = Parser::new(inner);
    let attr = parser.parse_ident().map_err(|_| ScimError::invalid_path("Invalid members PATCH path filter."))?;
    if !attr.eq_ignore_ascii_case("value") {
        return Err(ScimError::invalid_path("Only members[value eq \"...\"] is supported."));
    }
    let op = parser.parse_ident().map_err(|_| ScimError::invalid_path("Invalid operator in members PATCH path."))?;
    if !op.eq_ignore_ascii_case("eq") {
        return Err(ScimError::invalid_path("Only the eq operator is supported in members PATCH path."));
    }
    let value =
        parser.parse_quoted_string_any_quote().map_err(|_| ScimError::invalid_path("Expected a quoted value in members PATCH path."))?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(ScimError::invalid_path("Unexpected trailing characters in members PATCH path."));
    }
    Ok(Some(value))
}

/// Normalizes a SCIM PATCH attribute path into a lowercase attribute key, folding value-path
/// expressions such as `emails[type eq "work"].value` into `emails.value` and
/// `phoneNumbers[type eq "work"].value` into `phonenumbers.value`.
///
/// Returns `Err(ScimError::invalid_path(...))` if brackets are unbalanced or malformed.
pub(crate) fn normalize_patch_path(raw_path: &str) -> Result<String, ScimError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_LEN {
        return Err(ScimError::invalid_path("PATCH path is empty or too long."));
    }
    let stripped = strip_case_preserving_schema_prefix(trimmed);
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '[' {
            // Skip balanced bracket filter content while honoring quoted strings.
            let mut in_quote: Option<char> = None;
            let mut escaped = false;
            let mut closed = false;
            for inner in chars.by_ref() {
                if let Some(q) = in_quote {
                    if escaped {
                        escaped = false;
                    } else if inner == '\\' {
                        escaped = true;
                    } else if inner == q {
                        in_quote = None;
                    }
                } else if inner == '"' || inner == '\'' {
                    in_quote = Some(inner);
                } else if inner == ']' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err(ScimError::invalid_path("Unclosed '[' in PATCH path."));
            }
        } else if ch == ']' {
            return Err(ScimError::invalid_path("Unexpected ']' in PATCH path."));
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    Ok(out)
}

/// Returns `true` when `path` targets a non-core SCIM extension URN (such as Enterprise User).
pub(crate) fn is_extension_urn_path(raw_path: &str) -> bool {
    let lower = raw_path.trim().to_ascii_lowercase();
    lower.starts_with("urn:ietf:params:scim:schemas:extension:")
}

/// Strips a core SCIM User or Group schema URN prefix from a lowercase attribute path.
fn strip_schema_prefix(lower: &str) -> &str {
    lower
        .strip_prefix("urn:ietf:params:scim:schemas:core:2.0:user:")
        .or_else(|| lower.strip_prefix("urn:ietf:params:scim:schemas:core:2.0:group:"))
        .unwrap_or(lower)
}

/// Strips a core SCIM User or Group schema URN prefix case-insensitively while preserving the rest.
///
/// Uses checked `.get(..)` ranges so a multi-byte UTF-8 character straddling the prefix length
/// never panics.
fn strip_case_preserving_schema_prefix(raw: &str) -> &str {
    const USER_PREFIX: &str = "urn:ietf:params:scim:schemas:core:2.0:user:";
    const GROUP_PREFIX: &str = "urn:ietf:params:scim:schemas:core:2.0:group:";
    if raw.get(..USER_PREFIX.len()).is_some_and(|head| head.eq_ignore_ascii_case(USER_PREFIX)) {
        return raw.get(USER_PREFIX.len()..).unwrap_or(raw);
    }
    if raw.get(..GROUP_PREFIX.len()).is_some_and(|head| head.eq_ignore_ascii_case(GROUP_PREFIX)) {
        return raw.get(GROUP_PREFIX.len()..).unwrap_or(raw);
    }
    raw
}

/// Extracts a string literal from `literal`, returning `invalidFilter` if a boolean was supplied.
fn expect_string(literal: Literal, attr: &str) -> Result<String, ScimError> {
    match literal {
        Literal::Str(s) => Ok(s),
        Literal::Bool(_) => Err(ScimError::invalid_filter(format!("{attr} filter value must be a quoted string."))),
    }
}

/// Parses a complete SCIM filter expression into a flat list of `and`-joined [`RawClause`]s.
fn parse_raw_clauses(raw: &str) -> Result<Vec<RawClause>, ScimError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.len() > MAX_FILTER_LEN {
        return Err(ScimError::invalid_filter("Filter expression is too long."));
    }
    let mut parser = Parser::new(trimmed);
    let mut clauses = Vec::new();
    parser.parse_and_expr(&mut clauses, 0)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(ScimError::invalid_filter("Unexpected trailing tokens in filter expression."));
    }
    Ok(clauses)
}

/// Stateful cursor over a SCIM filter or PATCH path string.
struct Parser<'a> {
    /// Original input slice.
    src: &'a str,
    /// Current byte offset into `src`.
    pos: usize,
}

impl<'a> Parser<'a> {
    /// Creates a parser positioned at the start of `src`.
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    /// Remaining unparsed slice, returning `""` if `pos` is out of bounds or not a UTF-8 boundary.
    fn rest(&self) -> &'a str {
        self.src.get(self.pos..).unwrap_or("")
    }

    /// Whether the cursor has reached the end of input.
    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    /// Advances past any ASCII whitespace.
    fn skip_ws(&mut self) {
        while let Some(b) = self.src.as_bytes().get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Parses `term ( 'and' term )*`.
    fn parse_and_expr(&mut self, out: &mut Vec<RawClause>, depth: usize) -> Result<(), ScimError> {
        if depth > MAX_FILTER_DEPTH {
            return Err(ScimError::invalid_filter("Filter expression is nested too deeply."));
        }
        self.parse_term(out, depth)?;
        loop {
            self.skip_ws();
            if self.consume_keyword("and") {
                self.parse_term(out, depth)?;
            } else if self.peek_keyword("or") || self.peek_keyword("not") {
                return Err(ScimError::invalid_filter("Only the 'and' logical operator is supported."));
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Parses `'(' expr ')' | predicate`.
    fn parse_term(&mut self, out: &mut Vec<RawClause>, depth: usize) -> Result<(), ScimError> {
        self.skip_ws();
        if self.rest().starts_with('(') {
            self.pos += 1;
            self.parse_and_expr(out, depth + 1)?;
            self.skip_ws();
            if !self.rest().starts_with(')') {
                return Err(ScimError::invalid_filter("Missing closing ')' in filter expression."));
            }
            self.pos += 1;
            return Ok(());
        }
        if self.peek_keyword("not") {
            return Err(ScimError::invalid_filter("The 'not' filter operator is not supported."));
        }
        let clause = self.parse_predicate()?;
        if out.len() >= MAX_FILTER_CLAUSES {
            return Err(ScimError::invalid_filter("Too many filter clauses in one request."));
        }
        out.push(clause);
        Ok(())
    }

    /// Parses one attribute comparison predicate.
    fn parse_predicate(&mut self) -> Result<RawClause, ScimError> {
        self.skip_ws();
        let mut attr = self.parse_attr_path()?;
        let mut bracket_attr = None;
        let mut bracket_value = None;

        self.skip_ws();
        if self.rest().starts_with('[') {
            // Support both `emails[value eq "a@b.com"]` and `emails[type eq "work"].value eq "a@b.com"`.
            self.pos += 1;
            self.skip_ws();
            let sub_attr = self.parse_ident()?.to_ascii_lowercase();
            let sub_op = self.parse_ident()?;
            if !sub_op.eq_ignore_ascii_case("eq") {
                return Err(ScimError::invalid_filter("Only the 'eq' filter operator is supported."));
            }
            let sub_val = self.parse_literal()?;
            self.skip_ws();
            if !self.rest().starts_with(']') {
                return Err(ScimError::invalid_filter("Missing closing ']' in value filter."));
            }
            self.pos += 1;

            if self.rest().starts_with('.') {
                self.pos += 1;
                let suffix = self.parse_attr_path()?;
                attr.push('.');
                attr.push_str(&suffix);
                bracket_attr = Some(sub_attr);
                bracket_value = Some(sub_val);
            } else {
                // `emails[value eq "alice@acme.com"]` is complete on its own.
                attr.push('.');
                attr.push_str(&sub_attr);
                return Ok(RawClause { attr, bracket_attr: Some(sub_attr), bracket_value: None, value: sub_val });
            }
        }

        let op = self.parse_ident()?;
        if !op.eq_ignore_ascii_case("eq") {
            return Err(ScimError::invalid_filter("Only the 'eq' filter operator is supported."));
        }
        let value = self.parse_literal()?;
        Ok(RawClause { attr, bracket_attr, bracket_value, value })
    }

    /// Parses an attribute path such as `userName`, `emails.value`, or `urn:...:User:userName`.
    fn parse_attr_path(&mut self) -> Result<String, ScimError> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.src.as_bytes().get(self.pos) {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(ScimError::invalid_filter("Expected an attribute name in filter expression."));
        }
        let raw =
            self.src.get(start..self.pos).ok_or_else(|| ScimError::invalid_filter("Expected an attribute name in filter expression."))?;
        Ok(raw.to_ascii_lowercase())
    }

    /// Parses an ASCII identifier token (attribute segment or operator).
    fn parse_ident(&mut self) -> Result<&'a str, ScimError> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.src.as_bytes().get(self.pos) {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(ScimError::invalid_filter("Expected an identifier in filter expression."));
        }
        self.src.get(start..self.pos).ok_or_else(|| ScimError::invalid_filter("Expected an identifier in filter expression."))
    }

    /// Returns `true` when the next token matches `word` case-insensitively on a word boundary.
    ///
    /// Uses checked `.get(..)` so multi-byte UTF-8 characters (such as `💥`) never panic.
    fn peek_keyword(&self, word: &str) -> bool {
        let rest = self.rest();
        if !rest.get(..word.len()).is_some_and(|head| head.eq_ignore_ascii_case(word)) {
            return false;
        }
        match rest.as_bytes().get(word.len()) {
            None => true,
            Some(&b) => !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        }
    }

    /// Consumes `word` case-insensitively when followed by a word boundary.
    fn consume_keyword(&mut self, word: &str) -> bool {
        if self.peek_keyword(word) {
            self.pos += word.len();
            true
        } else {
            false
        }
    }

    /// Parses a double-quoted JSON string or an unquoted boolean literal (`true` / `false`).
    fn parse_literal(&mut self) -> Result<Literal, ScimError> {
        self.skip_ws();
        if self.rest().starts_with('"') {
            Ok(Literal::Str(self.parse_double_quoted_string()?))
        } else if self.consume_keyword("true") {
            Ok(Literal::Bool(true))
        } else if self.consume_keyword("false") {
            Ok(Literal::Bool(false))
        } else {
            Err(ScimError::invalid_filter("Expected a quoted string or boolean value in filter expression."))
        }
    }

    /// Parses a double-quoted string literal using JSON string unescaping rules.
    fn parse_double_quoted_string(&mut self) -> Result<String, ScimError> {
        self.skip_ws();
        if !self.rest().starts_with('"') {
            return Err(ScimError::invalid_filter("Expected a double-quoted string."));
        }
        let start = self.pos;
        self.pos += 1;
        let bytes = self.src.as_bytes();
        let mut escaped = false;
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            self.pos += 1;
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let raw_json = self
                    .src
                    .get(start..self.pos)
                    .ok_or_else(|| ScimError::invalid_filter("Malformed quoted string in filter expression."))?;
                return serde_json::from_str::<String>(raw_json)
                    .map_err(|_| ScimError::invalid_filter("Malformed quoted string in filter expression."));
            }
        }
        Err(ScimError::invalid_filter("Unterminated string in filter expression."))
    }

    /// Parses either a double-quoted or single-quoted string (for PATCH value filters).
    fn parse_quoted_string_any_quote(&mut self) -> Result<String, ScimError> {
        self.skip_ws();
        let Some(&quote) = self.src.as_bytes().get(self.pos) else {
            return Err(ScimError::invalid_path("Expected a quoted value."));
        };
        if quote == b'"' {
            return self.parse_double_quoted_string();
        }
        if quote != b'\'' {
            return Err(ScimError::invalid_path("Expected a quoted value."));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut escaped = false;
        while let Some(ch) = self.rest().chars().next() {
            self.pos += ch.len_utf8();
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                return Ok(out);
            } else {
                out.push(ch);
            }
        }
        Err(ScimError::invalid_path("Unterminated string in PATCH path."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies User filters parse all required attributes, `and` chains, parentheses, and bracket forms.
    #[test]
    fn parses_user_filters_and_rejects_unsupported_operators() {
        let uid = AccountId::new();
        let parsed = parse_user_filter(&format!(
            "userName eq \"alice@acme.com\" and externalId eq \"ext-1\" and id eq \"{uid}\" and emails.value eq \"alice@acme.com\" and displayName eq \"Alice\""
        ))
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                UserFilterClause::UserName("alice@acme.com".into()),
                UserFilterClause::ExternalId("ext-1".into()),
                UserFilterClause::Id(Some(uid)),
                UserFilterClause::Email("alice@acme.com".into()),
                UserFilterClause::DisplayName("Alice".into()),
            ]
        );

        let bracket = parse_user_filter("emails[type eq \"work\"].value eq \"a@acme.com\" AND (active eq false)").unwrap();
        assert_eq!(bracket, vec![UserFilterClause::Email("a@acme.com".into()), UserFilterClause::Active(false)]);

        let short_bracket = parse_user_filter("emails[value eq \"a@acme.com\"]").unwrap();
        assert_eq!(short_bracket, vec![UserFilterClause::Email("a@acme.com".into())]);

        for bad in [
            "userName co \"alice\"",
            "userName eq \"a\" or userName eq \"b\"",
            "not (userName eq \"a\")",
            "unknownAttr eq \"x\"",
            "userName eq \"unterminated",
        ] {
            assert!(parse_user_filter(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    /// Verifies Group filters and PATCH `members[value eq "..."]` paths parse cleanly.
    #[test]
    fn parses_group_filters_and_member_patch_paths() {
        let gid = GroupId::new();
        let parsed = parse_group_filter(&format!("displayName eq \"Design\" and externalId eq \"g-1\" and id eq \"{gid}\"")).unwrap();
        assert_eq!(
            parsed,
            vec![
                GroupFilterClause::DisplayName("Design".into()),
                GroupFilterClause::ExternalId("g-1".into()),
                GroupFilterClause::Id(Some(gid)),
            ]
        );

        assert_eq!(
            parse_member_value_filter_path("members[value eq \"019ae000-0000-7000-8000-000000000001\"]").unwrap(),
            Some("019ae000-0000-7000-8000-000000000001".into())
        );
        assert_eq!(parse_member_value_filter_path("members").unwrap(), None);
        assert!(parse_member_value_filter_path("members[value eq \"unclosed").is_err());

        assert_eq!(normalize_patch_path("emails[type eq \"work\"].value").unwrap(), "emails.value");
        assert_eq!(normalize_patch_path("urn:ietf:params:scim:schemas:core:2.0:User:title").unwrap(), "title");
    }

    /// Verifies `parse_scim_bool` accepts JSON booleans and Entra ID's `"True"` / `"False"` strings.
    #[test]
    fn parses_okta_and_entra_boolean_values() {
        assert!(parse_scim_bool(&serde_json::json!(true), "active").unwrap());
        assert!(!parse_scim_bool(&serde_json::json!(false), "active").unwrap());
        assert!(parse_scim_bool(&serde_json::json!("True"), "active").unwrap());
        assert!(!parse_scim_bool(&serde_json::json!("False"), "active").unwrap());
        assert!(parse_scim_bool(&serde_json::json!("maybe"), "active").is_err());
    }

    /// Verifies multi-byte UTF-8 characters (such as `💥`) at keyword or URN prefix byte offsets
    /// return SCIM errors instead of panicking on char-boundary slices.
    #[test]
    fn rejects_multibyte_utf8_in_filters_and_patch_paths_without_panicking() {
        // `💥` is 4 bytes, so slicing at 2 ("or"), 3 ("and"/"not"), 4 ("true"), or 41/42 (URN prefixes)
        // would panic without checked `str::get` ranges.
        for bad_filter in
            ["💥", "💥 eq \"a\"", "userName eq \"a\" 💥", "userName eq 💥", "userName eq \"a\" and 💥", "(💥)", "emails[💥 eq \"a\"]"]
        {
            assert!(parse_user_filter(bad_filter).is_err(), "{bad_filter:?} must return invalidFilter");
            assert!(parse_group_filter(bad_filter).is_err(), "{bad_filter:?} must return invalidFilter");
        }

        // Prefix lengths for core User/Group URNs are 41 and 42 bytes: place `💥` across both.
        let across_user_urn = format!("{}💥", "a".repeat(39));
        let across_group_urn = format!("{}💥", "a".repeat(40));
        assert_eq!(normalize_patch_path(&across_user_urn).unwrap(), across_user_urn);
        assert_eq!(normalize_patch_path(&across_group_urn).unwrap(), across_group_urn);
        assert_eq!(parse_member_value_filter_path("💥").unwrap(), None);
        assert!(parse_member_value_filter_path("members[💥 eq \"x\"]").is_err());
        assert!(parse_member_value_filter_path("members[value eq 💥]").is_err());
    }
}
