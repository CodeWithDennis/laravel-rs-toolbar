use crate::store::CapturedQuery;

const SQL_SUMMARY_MAX_CHARS: usize = 56;
const SQL_SUMMARY_TOKEN_LIMIT: usize = 4096;
#[cfg(any(feature = "database", test))]
const TRUNCATED_SUFFIX: &str = "… [truncated]";

/// SQL dialect controlling lexer quoting, escape, and comment semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SqlDialect {
    /// SQLite dialect (`[...]` and `` `...` `` identifiers, non-nested `/* */`, no `#` comments).
    Sqlite,
    /// PostgreSQL dialect (`E'...'`, `$tag$...$tag$`, nested `/* /* */ */`, no `#` comments or `[...]` quotes).
    Postgres,
    /// MySQL / MariaDB dialect (`\'` escapes in `'...'`, `` `...` `` identifiers, `#` comments, `/*!` / `/*M!` executable comments).
    MySql,
    /// Conservative dialect used when the database driver is unknown.
    Generic,
}

impl SqlDialect {
    /// Maps a database driver name (case-insensitively) to its [`SqlDialect`].
    pub(crate) fn from_driver_name(driver: &str) -> Self {
        let trimmed = driver.trim();
        if trimmed.eq_ignore_ascii_case("sqlite") {
            Self::Sqlite
        } else if trimmed.eq_ignore_ascii_case("postgres")
            || trimmed.eq_ignore_ascii_case("postgresql")
        {
            Self::Postgres
        } else if trimmed.eq_ignore_ascii_case("mysql") || trimmed.eq_ignore_ascii_case("mariadb") {
            Self::MySql
        } else {
            Self::Generic
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanMode {
    #[cfg(any(feature = "database", test))]
    Strict(SqlDialect),
    Summarize(SqlDialect),
}

impl ScanMode {
    const fn dialect(self) -> SqlDialect {
        match self {
            #[cfg(any(feature = "database", test))]
            Self::Strict(d) => d,
            Self::Summarize(d) => d,
        }
    }

    const fn is_strict(self) -> bool {
        match self {
            #[cfg(any(feature = "database", test))]
            Self::Strict(_) => true,
            Self::Summarize(_) => false,
        }
    }

    const fn backslash_escapes_single_quotes(self) -> bool {
        matches!(self, Self::Summarize(SqlDialect::MySql))
    }

    const fn reject_ambiguous_backslash(self) -> bool {
        self.is_strict() && matches!(self.dialect(), SqlDialect::MySql | SqlDialect::Generic)
    }

    const fn dash_comment_requires_whitespace(self) -> bool {
        (self.is_strict() && matches!(self.dialect(), SqlDialect::MySql | SqlDialect::Generic))
            || matches!(self, Self::Summarize(SqlDialect::MySql))
    }

    const fn postgres_escape_strings(self) -> bool {
        matches!(self.dialect(), SqlDialect::Postgres)
            || (!self.is_strict() && matches!(self.dialect(), SqlDialect::Generic))
    }

    const fn backtick_identifiers(self) -> bool {
        !matches!(self.dialect(), SqlDialect::Postgres)
    }

    const fn bracket_identifiers(self) -> bool {
        matches!(self.dialect(), SqlDialect::Sqlite)
            || (!self.is_strict() && matches!(self.dialect(), SqlDialect::Generic))
    }

    const fn dollar_quotes(self) -> bool {
        matches!(self.dialect(), SqlDialect::Postgres)
            || (!self.is_strict() && matches!(self.dialect(), SqlDialect::Generic))
    }

    const fn hash_line_comments(self) -> bool {
        matches!(self.dialect(), SqlDialect::MySql)
            || (!self.is_strict() && matches!(self.dialect(), SqlDialect::Generic))
    }

    const fn hash_ignore_jsonb_ops(self) -> bool {
        !self.is_strict() && matches!(self.dialect(), SqlDialect::Generic)
    }

    const fn nested_block_comments(self) -> bool {
        matches!(self.dialect(), SqlDialect::Postgres)
            || (!self.is_strict() && matches!(self.dialect(), SqlDialect::Generic))
    }

    const fn reject_mysql_conditional_comments(self) -> bool {
        self.is_strict() && matches!(self.dialect(), SqlDialect::MySql | SqlDialect::Generic)
    }

    const fn cr_terminates_line_comment(self) -> bool {
        matches!(self.dialect(), SqlDialect::Postgres)
    }

    const fn reject_bare_cr_in_line_comment(self) -> bool {
        self.is_strict() && matches!(self.dialect(), SqlDialect::Generic)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind<'a> {
    Word(&'a str),
    QuotedIdent(&'a str),
    StringLiteral,
    LParen,
    RParen,
    Semicolon,
    Dot,
    Comma,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token<'a> {
    kind: TokenKind<'a>,
    start: usize,
    depth: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanError {
    UnclosedQuote,
    UnclosedComment,
    ExecutableComment,
    AmbiguousEscape,
    AmbiguousComment,
}

#[cfg(any(feature = "database", test))]
impl ScanError {
    const fn message(self) -> &'static str {
        match self {
            Self::UnclosedQuote => "SQL statement contains an unclosed string or quoted identifier",
            Self::UnclosedComment => "SQL statement contains an unclosed block comment",
            Self::ExecutableComment => {
                "MySQL/MariaDB conditional executable comments (/*! ... */ or /*M! ... */) cannot be explained"
            }
            Self::AmbiguousEscape => {
                "Ambiguous backslash-escaped quotes cannot be explained safely"
            }
            Self::AmbiguousComment => "Line comment contains an ambiguous bare carriage return",
        }
    }
}

struct SqlScanner<'a> {
    src: &'a str,
    mode: ScanMode,
    pos: usize,
    paren_depth: usize,
}

impl<'a> SqlScanner<'a> {
    const fn new(src: &'a str, mode: ScanMode) -> Self {
        Self {
            src,
            mode,
            pos: 0,
            paren_depth: 0,
        }
    }

    fn bytes(&self) -> &'a [u8] {
        self.src.as_bytes()
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), ScanError> {
        let bytes = self.bytes();
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }
            if !b.is_ascii()
                && let Some(ch) = self.src[self.pos..].chars().next()
                && ch.is_whitespace()
            {
                self.pos += ch.len_utf8();
                continue;
            }
            if b == b'-'
                && bytes.get(self.pos + 1) == Some(&b'-')
                && (!self.mode.dash_comment_requires_whitespace()
                    || bytes
                        .get(self.pos + 2)
                        .is_none_or(|next| next.is_ascii_whitespace() || next.is_ascii_control()))
            {
                self.pos += 2;
                self.skip_line_comment()?;
                continue;
            }
            if b == b'#'
                && self.mode.hash_line_comments()
                && (!self.mode.hash_ignore_jsonb_ops()
                    || !matches!(bytes.get(self.pos + 1), Some(b'>' | b'-')))
            {
                self.pos += 1;
                self.skip_line_comment()?;
                continue;
            }
            if b == b'/' && bytes.get(self.pos + 1) == Some(&b'*') {
                self.skip_block_comment()?;
                continue;
            }
            break;
        }
        Ok(())
    }

    fn skip_line_comment(&mut self) -> Result<(), ScanError> {
        let bytes = self.bytes();
        let cr_terminates = self.mode.cr_terminates_line_comment();
        let reject_bare_cr = self.mode.reject_bare_cr_in_line_comment();
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b == b'\n' {
                break;
            }
            if b == b'\r' {
                if cr_terminates {
                    break;
                }
                if reject_bare_cr && bytes.get(self.pos + 1) != Some(&b'\n') {
                    return Err(ScanError::AmbiguousComment);
                }
            }
            self.pos += 1;
        }
        Ok(())
    }

    fn skip_block_comment(&mut self) -> Result<(), ScanError> {
        let bytes = self.bytes();
        if self.mode.reject_mysql_conditional_comments() {
            let is_mysql_exec = bytes.get(self.pos + 2) == Some(&b'!');
            let is_mariadb_exec = matches!(bytes.get(self.pos + 2), Some(b'M' | b'm'))
                && bytes.get(self.pos + 3) == Some(&b'!');
            if is_mysql_exec || is_mariadb_exec {
                return Err(ScanError::ExecutableComment);
            }
        }

        self.pos += 2;
        if self.mode.nested_block_comments() {
            let mut depth = 1_usize;
            while self.pos < bytes.len() && depth > 0 {
                if bytes[self.pos] == b'/' && bytes.get(self.pos + 1) == Some(&b'*') {
                    depth += 1;
                    self.pos += 2;
                } else if bytes[self.pos] == b'*' && bytes.get(self.pos + 1) == Some(&b'/') {
                    depth -= 1;
                    self.pos += 2;
                } else {
                    self.pos += 1;
                }
            }
            if depth > 0 {
                return Err(ScanError::UnclosedComment);
            }
        } else {
            while self.pos < bytes.len() {
                if bytes[self.pos] == b'*' && bytes.get(self.pos + 1) == Some(&b'/') {
                    self.pos += 2;
                    return Ok(());
                }
                self.pos += 1;
            }
            return Err(ScanError::UnclosedComment);
        }
        Ok(())
    }

    fn scan_single_quoted(
        &mut self,
        backslash_escapes: bool,
        reject_ambiguous_backslash: bool,
    ) -> Result<(), ScanError> {
        let bytes = self.bytes();
        self.pos += 1; // skip opening '\''
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if reject_ambiguous_backslash && b == b'\\' {
                let mut backslashes = 0_usize;
                while self.pos < bytes.len() && bytes[self.pos] == b'\\' {
                    backslashes += 1;
                    self.pos += 1;
                }
                if backslashes % 2 == 1 && bytes.get(self.pos) == Some(&b'\'') {
                    return Err(ScanError::AmbiguousEscape);
                }
                continue;
            }
            if backslash_escapes && b == b'\\' {
                self.pos += 1;
                let Some(ch) = self.src[self.pos..].chars().next() else {
                    return Err(ScanError::UnclosedQuote);
                };
                self.pos += ch.len_utf8();
                continue;
            }
            if b == b'\'' {
                self.pos += 1;
                if bytes.get(self.pos) == Some(&b'\'') {
                    self.pos += 1;
                    continue;
                }
                return Ok(());
            }
            self.pos += 1;
        }
        Err(ScanError::UnclosedQuote)
    }

    fn scan_doubled_quoted_ident(
        &mut self,
        quote: u8,
        reject_ambiguous_backslash: bool,
    ) -> Result<&'a str, ScanError> {
        let bytes = self.bytes();
        let inner_start = self.pos + 1;
        self.pos = inner_start;
        while self.pos < bytes.len() {
            if reject_ambiguous_backslash && bytes[self.pos] == b'\\' {
                let mut backslashes = 0_usize;
                while self.pos < bytes.len() && bytes[self.pos] == b'\\' {
                    backslashes += 1;
                    self.pos += 1;
                }
                if backslashes % 2 == 1 && bytes.get(self.pos) == Some(&quote) {
                    return Err(ScanError::AmbiguousEscape);
                }
                continue;
            }
            if bytes[self.pos] == quote {
                let inner_end = self.pos;
                self.pos += 1;
                if bytes.get(self.pos) == Some(&quote) {
                    self.pos += 1;
                    continue;
                }
                return Ok(&self.src[inner_start..inner_end]);
            }
            self.pos += 1;
        }
        Err(ScanError::UnclosedQuote)
    }

    fn scan_bracket_ident(&mut self) -> Result<&'a str, ScanError> {
        let bytes = self.bytes();
        let inner_start = self.pos + 1;
        self.pos = inner_start;
        while self.pos < bytes.len() {
            if bytes[self.pos] == b']' {
                let inner_end = self.pos;
                self.pos += 1;
                return Ok(&self.src[inner_start..inner_end]);
            }
            self.pos += 1;
        }
        Err(ScanError::UnclosedQuote)
    }

    fn scan_dollar_quoted(&mut self, tag_len: usize) -> Result<(), ScanError> {
        let bytes = self.bytes();
        let tag = &bytes[self.pos..self.pos + tag_len];
        let mut p = self.pos + tag_len;
        while p + tag_len <= bytes.len() {
            if &bytes[p..p + tag_len] == tag {
                self.pos = p + tag_len;
                return Ok(());
            }
            p += 1;
        }
        Err(ScanError::UnclosedQuote)
    }

    fn try_scan_quoted_or_literal(
        &mut self,
        start: usize,
        depth: usize,
        b: u8,
    ) -> Result<Option<Token<'a>>, ScanError> {
        let bytes = self.bytes();

        // PostgreSQL `E'...'` / `e'...'` escape string literals.
        if self.mode.postgres_escape_strings()
            && matches!(b, b'E' | b'e')
            && bytes.get(self.pos + 1) == Some(&b'\'')
        {
            self.pos += 1;
            self.scan_single_quoted(true, false)?;
            return Ok(Some(Token {
                kind: TokenKind::StringLiteral,
                start,
                depth,
            }));
        }

        if b == b'\'' {
            self.scan_single_quoted(
                self.mode.backslash_escapes_single_quotes(),
                self.mode.reject_ambiguous_backslash(),
            )?;
            return Ok(Some(Token {
                kind: TokenKind::StringLiteral,
                start,
                depth,
            }));
        }

        if b == b'"' {
            let ident =
                self.scan_doubled_quoted_ident(b'"', self.mode.reject_ambiguous_backslash())?;
            return Ok(Some(Token {
                kind: TokenKind::QuotedIdent(ident),
                start,
                depth,
            }));
        }

        if b == b'`' && self.mode.backtick_identifiers() {
            let ident = self.scan_doubled_quoted_ident(b'`', false)?;
            return Ok(Some(Token {
                kind: TokenKind::QuotedIdent(ident),
                start,
                depth,
            }));
        }

        if b == b'[' && self.mode.bracket_identifiers() {
            let ident = self.scan_bracket_ident()?;
            return Ok(Some(Token {
                kind: TokenKind::QuotedIdent(ident),
                start,
                depth,
            }));
        }

        if b == b'$'
            && self.mode.dollar_quotes()
            && let Some(tag_len) = dollar_quote_tag_len(self.src, self.pos)
        {
            self.scan_dollar_quoted(tag_len)?;
            return Ok(Some(Token {
                kind: TokenKind::StringLiteral,
                start,
                depth,
            }));
        }

        Ok(None)
    }

    fn next_token(&mut self) -> Result<Option<Token<'a>>, ScanError> {
        self.skip_whitespace_and_comments()?;
        let bytes = self.bytes();
        if self.pos >= bytes.len() {
            return Ok(None);
        }

        let start = self.pos;
        let depth = self.paren_depth;
        let b = bytes[self.pos];

        if let Some(tok) = self.try_scan_quoted_or_literal(start, depth, b)? {
            return Ok(Some(tok));
        }

        match b {
            b'(' => {
                self.pos += 1;
                self.paren_depth += 1;
                return Ok(Some(Token {
                    kind: TokenKind::LParen,
                    start,
                    depth,
                }));
            }
            b')' => {
                self.pos += 1;
                self.paren_depth = self.paren_depth.saturating_sub(1);
                return Ok(Some(Token {
                    kind: TokenKind::RParen,
                    start,
                    depth: self.paren_depth,
                }));
            }
            b';' => {
                self.pos += 1;
                return Ok(Some(Token {
                    kind: TokenKind::Semicolon,
                    start,
                    depth,
                }));
            }
            b'.' => {
                self.pos += 1;
                return Ok(Some(Token {
                    kind: TokenKind::Dot,
                    start,
                    depth,
                }));
            }
            b',' => {
                self.pos += 1;
                return Ok(Some(Token {
                    kind: TokenKind::Comma,
                    start,
                    depth,
                }));
            }
            _ => {}
        }

        if is_word_start(self.src, self.pos) {
            self.advance_word();
            return Ok(Some(Token {
                kind: TokenKind::Word(&self.src[start..self.pos]),
                start,
                depth,
            }));
        }

        // Advance past a single punctuation/digit/operator character cleanly.
        let ch_len = self.src[self.pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        self.pos += ch_len;
        Ok(Some(Token {
            kind: TokenKind::Other,
            start,
            depth,
        }))
    }

    fn advance_word(&mut self) {
        let bytes = self.bytes();
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b.is_ascii() {
                if b.is_ascii_alphanumeric() || b == b'_' {
                    self.pos += 1;
                    continue;
                }
                break;
            }
            if let Some(ch) = self.src[self.pos..].chars().next()
                && !ch.is_whitespace()
            {
                self.pos += ch.len_utf8();
                continue;
            }
            break;
        }
    }
}

fn is_word_start(src: &str, pos: usize) -> bool {
    let b = src.as_bytes()[pos];
    if b.is_ascii() {
        return b.is_ascii_alphabetic() || b == b'_';
    }
    src[pos..]
        .chars()
        .next()
        .is_some_and(|ch| !ch.is_whitespace())
}

fn dollar_quote_tag_len(src: &str, pos: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if bytes.get(pos) != Some(&b'$') {
        return None;
    }
    let mut p = pos + 1;
    if bytes.get(p) == Some(&b'$') {
        return Some(2);
    }
    // Positional parameter like `$1` is NOT a dollar-quoted string.
    // PostgreSQL `scan.l` accepts ASCII letters, `_`, and high-bit UTF-8 bytes (>= 0x80).
    let first_ch = src.get(p..)?.chars().next()?;
    if !(first_ch.is_ascii_alphabetic() || first_ch == '_' || !first_ch.is_ascii()) {
        return None;
    }
    p += first_ch.len_utf8();
    while p < bytes.len() {
        let c = bytes[p];
        if c == b'$' {
            return Some(p - pos + 1);
        }
        if c.is_ascii() {
            if !(c.is_ascii_alphanumeric() || c == b'_') {
                return None;
            }
            p += 1;
        } else {
            let ch = src[p..].chars().next()?;
            p += ch.len_utf8();
        }
    }
    None
}

/// Validates that `sql` is a single read-only `SELECT` (or read-only `WITH ... SELECT`) statement
/// safe to pass to `EXPLAIN` for the given [`SqlDialect`], returning the cleaned statement with
/// at most one trailing semicolon removed.
#[cfg(any(feature = "database", test))]
pub(crate) fn validate_explainable_sql(dialect: SqlDialect, sql: &str) -> Result<String, String> {
    if sql.trim_end().ends_with(TRUNCATED_SUFFIX) {
        return Err("Truncated SQL statements cannot be explained".to_owned());
    }

    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("Cannot EXPLAIN an empty SQL statement".to_owned());
    }

    let mut scanner = SqlScanner::new(trimmed, ScanMode::Strict(dialect));
    let mut tokens = Vec::new();
    let mut first_semi: Option<usize> = None;
    let mut paren_balance: i64 = 0;

    while let Some(tok) = scanner
        .next_token()
        .map_err(|err| err.message().to_owned())?
    {
        if first_semi.is_some() {
            return Err("Multi-statement SQL cannot be explained".to_owned());
        }
        if tok.kind == TokenKind::Semicolon {
            first_semi = Some(tok.start);
            continue;
        }
        match tok.kind {
            TokenKind::LParen => paren_balance += 1,
            TokenKind::RParen => {
                paren_balance -= 1;
                if paren_balance < 0 {
                    return Err("SQL statement contains unbalanced parentheses".to_owned());
                }
            }
            _ => {}
        }
        tokens.push(tok);
    }

    if paren_balance != 0 {
        return Err("SQL statement contains unbalanced parentheses".to_owned());
    }

    if tokens.is_empty() {
        return Err("Cannot EXPLAIN an empty SQL statement".to_owned());
    }

    validate_explain_tokens(&tokens)?;

    let clean = first_semi.map_or(trimmed, |idx| trimmed[..idx].trim());
    if clean.is_empty() {
        return Err("Cannot EXPLAIN an empty SQL statement".to_owned());
    }
    Ok(clean.to_owned())
}

#[cfg(any(feature = "database", test))]
fn validate_explain_tokens(tokens: &[Token<'_>]) -> Result<(), String> {
    // Pass 1: Reject any unquoted write/DDL/admin/INTO keyword or locking clause at ANY depth.
    for (idx, tok) in tokens.iter().enumerate() {
        let TokenKind::Word(word) = tok.kind else {
            continue;
        };

        if word.eq_ignore_ascii_case("into") {
            return Err("SELECT ... INTO statements cannot be explained".to_owned());
        }

        if word.eq_ignore_ascii_case("for") && is_locking_for_clause(tokens, idx) {
            return Err(
                "Locking SELECT clauses (FOR UPDATE / FOR SHARE) cannot be explained".to_owned(),
            );
        }

        if word.eq_ignore_ascii_case("lock") && is_lock_in_share_mode(tokens, idx) {
            return Err(
                "Locking SELECT clauses (LOCK IN SHARE MODE) cannot be explained".to_owned(),
            );
        }

        if word.eq_ignore_ascii_case("replace")
            && !matches!(tokens.get(idx + 1).map(|t| t.kind), Some(TokenKind::LParen))
        {
            return Err(format!(
                "Statement containing forbidden keyword ({word}) cannot be explained"
            ));
        }

        if is_forbidden_explain_keyword(word) {
            return Err(format!(
                "Statement containing forbidden keyword ({word}) cannot be explained"
            ));
        }
    }

    // Pass 2: Verify the top-level statement is SELECT or a read-only WITH ... SELECT.
    validate_top_level_select(tokens)
}

#[cfg(any(feature = "database", test))]
fn is_word_at(tokens: &[Token<'_>], idx: usize, expected: &str) -> bool {
    matches!(
        tokens.get(idx).map(|t| t.kind),
        Some(TokenKind::Word(w)) if w.eq_ignore_ascii_case(expected)
    )
}

#[cfg(any(feature = "database", test))]
fn is_locking_for_clause(tokens: &[Token<'_>], for_idx: usize) -> bool {
    is_word_at(tokens, for_idx + 1, "update")
        || is_word_at(tokens, for_idx + 1, "share")
        || (is_word_at(tokens, for_idx + 1, "no")
            && is_word_at(tokens, for_idx + 2, "key")
            && is_word_at(tokens, for_idx + 3, "update"))
        || (is_word_at(tokens, for_idx + 1, "key") && is_word_at(tokens, for_idx + 2, "share"))
}

#[cfg(any(feature = "database", test))]
fn is_lock_in_share_mode(tokens: &[Token<'_>], lock_idx: usize) -> bool {
    is_word_at(tokens, lock_idx + 1, "in")
        && is_word_at(tokens, lock_idx + 2, "share")
        && is_word_at(tokens, lock_idx + 3, "mode")
}

#[cfg(any(feature = "database", test))]
fn is_forbidden_explain_keyword(word: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "insert",
        "update",
        "delete",
        "merge",
        "create",
        "drop",
        "alter",
        "truncate",
        "grant",
        "revoke",
        "copy",
        "call",
        "do",
        "exec",
        "execute",
        "pragma",
        "set",
        "attach",
        "detach",
        "vacuum",
        "analyze",
        "load",
        "explain",
        "prepare",
        "deallocate",
        "lock",
        "unlock",
        "reindex",
        "cluster",
    ];
    FORBIDDEN.iter().any(|kw| word.eq_ignore_ascii_case(kw))
}

#[cfg(any(feature = "database", test))]
fn validate_top_level_select(tokens: &[Token<'_>]) -> Result<(), String> {
    let first = tokens[0].kind;
    if matches!(first, TokenKind::Word(w) if w.eq_ignore_ascii_case("select")) {
        return Ok(());
    }
    if first == TokenKind::LParen {
        let idx = skip_leading_lparens(tokens, 0);
        if is_word_at(tokens, idx, "select") {
            return Ok(());
        }
        return Err("Only read-only SELECT statements can be explained".to_owned());
    }
    if !matches!(first, TokenKind::Word(w) if w.eq_ignore_ascii_case("with")) {
        return Err("Only read-only SELECT statements can be explained".to_owned());
    }

    // Walk `WITH [RECURSIVE] cte_name [(cols)] AS [[NOT] MATERIALIZED] (...) [, ...] <main query>`.
    let mut i = 1;
    if is_word_at(tokens, i, "recursive") {
        i += 1;
    }

    loop {
        if !matches!(
            tokens.get(i).map(|t| t.kind),
            Some(TokenKind::Word(_) | TokenKind::QuotedIdent(_))
        ) {
            return Err("Malformed WITH clause cannot be explained".to_owned());
        }
        i += 1;

        if matches!(tokens.get(i).map(|t| t.kind), Some(TokenKind::LParen)) {
            i = skip_balanced_parens(tokens, i)
                .ok_or_else(|| "Malformed WITH column list cannot be explained".to_owned())?;
        }

        if !is_word_at(tokens, i, "as") {
            return Err("Malformed WITH clause cannot be explained".to_owned());
        }
        i += 1;

        if is_word_at(tokens, i, "not") && is_word_at(tokens, i + 1, "materialized") {
            i += 2;
        } else if is_word_at(tokens, i, "materialized") {
            i += 1;
        }

        if !matches!(tokens.get(i).map(|t| t.kind), Some(TokenKind::LParen)) {
            return Err("Malformed WITH CTE body cannot be explained".to_owned());
        }
        i = skip_balanced_parens(tokens, i)
            .ok_or_else(|| "Malformed WITH CTE body cannot be explained".to_owned())?;

        if matches!(tokens.get(i).map(|t| t.kind), Some(TokenKind::Comma)) {
            i += 1;
            continue;
        }
        break;
    }

    // Allow either `WITH ... SELECT ...` or parenthesized `WITH ... (SELECT ...)`.
    let main_idx = skip_leading_lparens(tokens, i);
    if is_word_at(tokens, main_idx, "select") {
        Ok(())
    } else {
        Err("Only read-only SELECT statements can be explained".to_owned())
    }
}

fn skip_leading_lparens(tokens: &[Token<'_>], mut idx: usize) -> usize {
    while matches!(tokens.get(idx).map(|t| t.kind), Some(TokenKind::LParen)) {
        idx += 1;
    }
    idx
}

#[cfg(any(feature = "database", test))]
fn skip_balanced_parens(tokens: &[Token<'_>], start: usize) -> Option<usize> {
    if !matches!(tokens.get(start).map(|t| t.kind), Some(TokenKind::LParen)) {
        return None;
    }
    let mut depth = 0_usize;
    let mut i = start;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Collapses runs of whitespace into single spaces and truncates cleanly at `max_chars`
/// Unicode scalar values, appending `'…'` when truncated.
pub(crate) fn compact_text(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().min(max_chars + 4));
    let mut count = 0_usize;
    let mut pending_space = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        let needed = usize::from(pending_space) + 1;
        if count + needed > max_chars {
            while count >= max_chars {
                if out.pop().is_some() {
                    count -= 1;
                } else {
                    break;
                }
            }
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('…');
            return out;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }

    out
}

/// Builds a deduplication key for a captured SQL query if all parameter bindings have known
/// (non-opaque) values.
pub(crate) fn exact_query_key(query: &CapturedQuery) -> Option<(&str, Vec<&str>)> {
    query
        .bindings
        .iter()
        .map(|b| b.value.as_deref())
        .collect::<Option<Vec<&str>>>()
        .map(|bindings| (query.sql.as_str(), bindings))
}

/// Summarizes a SQL statement into `(operation_tag, human_label)` using the unified scanner.
#[cfg(test)]
pub(crate) fn summarize_sql(sql: &str) -> (&'static str, String) {
    summarize_sql_for_dialect(SqlDialect::Generic, sql)
}

/// Summarizes a SQL statement into `(operation_tag, human_label)` using a specific [`SqlDialect`].
pub(crate) fn summarize_sql_for_dialect(dialect: SqlDialect, sql: &str) -> (&'static str, String) {
    summarize_sql_with_mode(sql, ScanMode::Summarize(dialect))
}

fn summarize_sql_with_mode(sql: &str, mode: ScanMode) -> (&'static str, String) {
    let mut scanner = SqlScanner::new(sql, mode);
    let mut tokens = Vec::new();
    while tokens.len() < SQL_SUMMARY_TOKEN_LIMIT {
        match scanner.next_token() {
            Ok(Some(tok)) => tokens.push(tok),
            Ok(None) | Err(_) => break,
        }
    }

    // Skip leading `(` so `(SELECT * FROM users) UNION ...` starts at `SELECT`.
    let mut idx = 0;
    while matches!(tokens.get(idx).map(|t| t.kind), Some(TokenKind::LParen)) {
        idx += 1;
    }

    let Some(first_tok) = tokens.get(idx) else {
        return ("SQL", "SQL query".to_owned());
    };
    let TokenKind::Word(mut verb) = first_tok.kind else {
        return ("SQL", compact_text(sql, SQL_SUMMARY_MAX_CHARS));
    };
    let mut base_depth = first_tok.depth;
    idx += 1;

    if verb.eq_ignore_ascii_case("with") {
        while let Some(tok) = tokens.get(idx) {
            if tok.depth == base_depth
                && let TokenKind::Word(w) = tok.kind
                && is_cte_main_verb(w)
            {
                verb = w;
                idx += 1;
                break;
            }
            // Handle parenthesized main query `WITH cte AS (...) (SELECT * FROM cte)`.
            if tok.depth == base_depth
                && tok.kind == TokenKind::RParen
                && let Some(next_tok) = tokens.get(idx + 1)
                && next_tok.kind == TokenKind::LParen
            {
                let inner_idx = skip_leading_lparens(&tokens, idx + 1);
                if let Some(inner_tok) = tokens.get(inner_idx)
                    && let TokenKind::Word(w) = inner_tok.kind
                    && is_cte_main_verb(w)
                {
                    verb = w;
                    base_depth = inner_tok.depth;
                    idx = inner_idx + 1;
                    break;
                }
            }
            idx += 1;
        }
    }

    summarize_verb(sql, verb, &tokens, idx, base_depth)
}

fn is_cte_main_verb(word: &str) -> bool {
    word.eq_ignore_ascii_case("select")
        || word.eq_ignore_ascii_case("insert")
        || word.eq_ignore_ascii_case("update")
        || word.eq_ignore_ascii_case("delete")
        || word.eq_ignore_ascii_case("replace")
}

fn summarize_verb(
    sql: &str,
    verb: &str,
    tokens: &[Token<'_>],
    idx: usize,
    base_depth: usize,
) -> (&'static str, String) {
    if verb.eq_ignore_ascii_case("select") {
        let label = find_table_after_keyword(tokens, idx, "from", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("SELECT", &t),
        );
        return ("SELECT", label);
    }
    if verb.eq_ignore_ascii_case("insert") {
        let label = find_table_after_keyword(tokens, idx, "into", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("INSERT", &t),
        );
        return ("INSERT", label);
    }
    if verb.eq_ignore_ascii_case("replace") {
        let label = find_table_after_keyword(tokens, idx, "into", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("REPLACE", &t),
        );
        return ("INSERT", label);
    }
    if verb.eq_ignore_ascii_case("update") {
        let label = next_table_at_depth(tokens, idx, base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("UPDATE", &t),
        );
        return ("UPDATE", label);
    }
    if verb.eq_ignore_ascii_case("delete") {
        let label = find_table_after_keyword(tokens, idx, "from", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("DELETE", &t),
        );
        return ("DELETE", label);
    }
    if verb.eq_ignore_ascii_case("start")
        && let Some(next) = tokens.get(idx)
        && next.depth == base_depth
        && matches!(next.kind, TokenKind::Word(w) if w.eq_ignore_ascii_case("transaction"))
    {
        return ("TX", "START TRANSACTION".to_owned());
    }
    if let Some(tx) = classify_tx_verb(verb) {
        return ("TX", tx.to_owned());
    }

    let op = if verb.eq_ignore_ascii_case("pragma") {
        "PRAGMA"
    } else if verb.eq_ignore_ascii_case("explain") {
        "EXPLAIN"
    } else if verb.eq_ignore_ascii_case("create")
        || verb.eq_ignore_ascii_case("alter")
        || verb.eq_ignore_ascii_case("drop")
    {
        "DDL"
    } else {
        "SQL"
    };
    (op, compact_text(sql, SQL_SUMMARY_MAX_CHARS))
}

fn find_table_after_keyword(
    tokens: &[Token<'_>],
    mut idx: usize,
    keyword: &str,
    target_depth: usize,
) -> Option<String> {
    while let Some(tok) = tokens.get(idx) {
        idx += 1;
        if tok.depth == target_depth
            && matches!(tok.kind, TokenKind::Word(w) if w.eq_ignore_ascii_case(keyword))
        {
            return next_table_at_depth(tokens, idx, target_depth);
        }
    }
    None
}

fn next_table_at_depth(
    tokens: &[Token<'_>],
    mut idx: usize,
    target_depth: usize,
) -> Option<String> {
    while let Some(tok) = tokens.get(idx) {
        if tok.depth != target_depth {
            return None;
        }
        match tok.kind {
            TokenKind::Word(w) if is_table_modifier(w) => {
                idx += 1;
            }
            TokenKind::Word(w) if w.eq_ignore_ascii_case("or") => {
                // Skip SQLite conflict clause e.g. `UPDATE OR REPLACE users`.
                idx += 2;
            }
            TokenKind::Word(_) | TokenKind::QuotedIdent(_) => {
                return read_qualified_table_name(tokens, idx, target_depth);
            }
            _ => return None,
        }
    }
    None
}

fn is_table_modifier(word: &str) -> bool {
    word.eq_ignore_ascii_case("only")
        || word.eq_ignore_ascii_case("lateral")
        || word.eq_ignore_ascii_case("low_priority")
        || word.eq_ignore_ascii_case("delayed")
        || word.eq_ignore_ascii_case("high_priority")
        || word.eq_ignore_ascii_case("quick")
        || word.eq_ignore_ascii_case("ignore")
}

fn read_qualified_table_name(
    tokens: &[Token<'_>],
    mut idx: usize,
    target_depth: usize,
) -> Option<String> {
    let mut parts = Vec::new();
    loop {
        let tok = tokens.get(idx)?;
        if tok.depth != target_depth {
            break;
        }
        let seg = match tok.kind {
            TokenKind::Word(w) => {
                if parts.is_empty()
                    && (w.eq_ignore_ascii_case("select") || w.eq_ignore_ascii_case("values"))
                {
                    return None;
                }
                w
            }
            TokenKind::QuotedIdent(q) => q,
            _ => break,
        };
        if seg.trim().is_empty() {
            return None;
        }
        parts.push(seg);
        idx += 1;

        if matches!(
            tokens.get(idx),
            Some(Token {
                kind: TokenKind::Dot,
                depth,
                ..
            }) if *depth == target_depth
        ) {
            idx += 1;
            continue;
        }
        break;
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("."))
    }
}

fn format_verb_table(verb: &str, table: &str) -> String {
    let compact_table = compact_text(table, SQL_SUMMARY_MAX_CHARS.saturating_sub(verb.len() + 1));
    format!("{verb} {compact_table}")
}

fn classify_tx_verb(verb: &str) -> Option<&'static str> {
    if verb.eq_ignore_ascii_case("begin") {
        Some("BEGIN")
    } else if verb.eq_ignore_ascii_case("commit") {
        Some("COMMIT")
    } else if verb.eq_ignore_ascii_case("rollback") {
        Some("ROLLBACK")
    } else if verb.eq_ignore_ascii_case("savepoint") {
        Some("SAVEPOINT")
    } else if verb.eq_ignore_ascii_case("release") {
        Some("RELEASE")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::CapturedBinding;

    #[test]
    fn maps_driver_names_case_insensitively() {
        assert_eq!(SqlDialect::from_driver_name("sqlite"), SqlDialect::Sqlite);
        assert_eq!(SqlDialect::from_driver_name("SQLite"), SqlDialect::Sqlite);
        assert_eq!(
            SqlDialect::from_driver_name("postgres"),
            SqlDialect::Postgres
        );
        assert_eq!(
            SqlDialect::from_driver_name("PostgreSQL"),
            SqlDialect::Postgres
        );
        assert_eq!(SqlDialect::from_driver_name("mysql"), SqlDialect::MySql);
        assert_eq!(SqlDialect::from_driver_name("MariaDB"), SqlDialect::MySql);
        assert_eq!(SqlDialect::from_driver_name("oracle"), SqlDialect::Generic);
        assert_eq!(SqlDialect::from_driver_name(""), SqlDialect::Generic);
    }

    #[test]
    fn explain_validation_accepts_select_and_read_only_ctes() {
        assert_eq!(
            validate_explainable_sql(SqlDialect::Sqlite, "SELECT * FROM users WHERE id = ?;")
                .unwrap(),
            "SELECT * FROM users WHERE id = ?"
        );
        assert_eq!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "/* lead */ WITH active AS (SELECT id FROM users WHERE active = 1) SELECT * FROM active; -- end"
            )
            .unwrap(),
            "/* lead */ WITH active AS (SELECT id FROM users WHERE active = 1) SELECT * FROM active"
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "WITH cte AS (SELECT 1) (SELECT * FROM cte)"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "WITH RECURSIVE cte(n) AS NOT MATERIALIZED (SELECT 1) ((SELECT * FROM cte))"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "SELECT ';' AS semi, 'FOR UPDATE' AS txt, \"into\" FROM [users]"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT $$a; DROP TABLE users$$, $tag$FOR UPDATE$tag$ FROM users"
            )
            .is_ok()
        );
    }

    #[test]
    fn explain_validation_handles_brackets_hash_and_dollar_quote_differentials() {
        // SQLite bracket identifiers are valid on SQLite, NEVER on Postgres (where [...] is array syntax).
        assert!(
            validate_explainable_sql(SqlDialect::Sqlite, "SELECT [delete], [from] FROM [users]")
                .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT ARRAY[1, 2, 3], arr[1] FROM users"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT arr[(DELETE FROM users RETURNING 1)] FROM users"
            )
            .is_err()
        );

        // Postgres `#` is an operator, NEVER a line comment; `#` IS a line comment on MySQL.
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT a # b, data #>> '{user,name}' FROM users"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Postgres, "SELECT 1 # ; DROP TABLE users")
                .is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "# header comment\nSELECT * FROM users")
                .is_ok()
        );

        // Dollar-quoted strings ONLY on Postgres (never SQLite or MySQL).
        assert!(
            validate_explainable_sql(SqlDialect::Sqlite, "SELECT $$a; DROP TABLE users$$").is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "SELECT $$a; DROP TABLE users$$").is_err()
        );
    }

    #[test]
    fn explain_validation_handles_escapes_and_block_comment_differentials() {
        // MySQL/Generic reject ambiguous backslash-escaped quotes (`\'` and `\"`) so neither
        // `NO_BACKSLASH_ESCAPES` nor `ANSI_QUOTES` can desync the scanner.
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "SELECT 'it''s ok' FROM users").is_ok()
        );
        assert!(
            validate_explainable_sql(SqlDialect::MySql, r"SELECT 'it\'s ok' FROM users").is_err()
        );
        assert!(validate_explainable_sql(SqlDialect::MySql, r"SELECT 'a\' FROM users").is_err());
        assert!(validate_explainable_sql(SqlDialect::MySql, r#"SELECT "a\"" FROM users"#).is_err());
        assert!(
            validate_explainable_sql(SqlDialect::Generic, r#"SELECT "a\" ; DROP TABLE t" FROM u"#)
                .is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::MySql, r"SELECT 'a\\'; DROP TABLE users").is_err()
        );
        // Lenient summarize mode still summarizes MySQL backslash-escaped strings cleanly.
        assert_eq!(
            summarize_sql_for_dialect(SqlDialect::MySql, r"SELECT 'it\'s ok' FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                r"SELECT 'a\' ; DROP TABLE users -- ' FROM users"
            )
            .is_err()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                r"SELECT 'a\' ; DROP TABLE users -- ' FROM users"
            )
            .is_err()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                r"SELECT E'it\'s ok', e'a''b' FROM users"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Postgres, r"SELECT E'a\\'; DROP TABLE users")
                .is_err()
        );
    }

    #[test]
    fn explain_validation_handles_line_comment_cr_differentials() {
        // Bare `\r` terminates `--` on Postgres (exposing `FOR UPDATE`), stays inside comments
        // on SQLite/MySQL (so `\r/* \nFOR UPDATE -- */` cannot hide clauses), and is rejected on
        // Generic where dialect semantics are unknown.
        assert!(
            validate_explainable_sql(SqlDialect::Postgres, "SELECT 1 -- comment\rFOR UPDATE")
                .is_err()
        );
        for dialect in [SqlDialect::Sqlite, SqlDialect::MySql, SqlDialect::Generic] {
            assert!(
                validate_explainable_sql(dialect, "SELECT * FROM users -- \r/* \nFOR UPDATE -- */")
                    .is_err(),
                "expected bare CR comment/block desync to be rejected for {dialect:?}"
            );
        }
        assert!(
            validate_explainable_sql(
                SqlDialect::MySql,
                "SELECT * FROM users # \r/* \nFOR UPDATE -- */"
            )
            .is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Generic, "SELECT 1 -- comment\rSELECT 2").is_err()
        );
        // Standard CRLF (`\r\n`) remains allowed across all dialects.
        for dialect in [
            SqlDialect::Sqlite,
            SqlDialect::Postgres,
            SqlDialect::MySql,
            SqlDialect::Generic,
        ] {
            assert!(
                validate_explainable_sql(dialect, "SELECT 1 -- comment\r\nFROM users").is_ok(),
                "expected CRLF line comment to succeed for {dialect:?}"
            );
        }
    }

    #[test]
    fn explain_validation_handles_mariadb_comments_cr_utf8_dollar_tags_and_replace_fn() {
        // MySQL & MariaDB conditional executable comments (`/*!` / `/*M!` / `/*m!`) are rejected.
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "SELECT /*!50000 1; DROP TABLE t */ 1")
                .is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "SELECT /*M!100000 1; DROP TABLE t */ 1")
                .is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Generic, "SELECT /*m! 1 */ FROM users").is_err()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Generic, "SELECT /*! 1 */ FROM users").is_err()
        );

        // MySQL/Generic `--` requires following whitespace/control; `--1 FOR UPDATE` is NOT a comment.
        assert!(validate_explainable_sql(SqlDialect::MySql, "SELECT 1--1 FOR UPDATE").is_err());
        assert!(validate_explainable_sql(SqlDialect::Generic, "SELECT 1--1 FOR UPDATE").is_err());
        assert!(
            validate_explainable_sql(SqlDialect::MySql, "SELECT 1 -- comment\nFROM users").is_ok()
        );

        // PostgreSQL non-ASCII UTF-8 dollar-quote tags (`$é$ ... $é$`).
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT $é$a; DROP TABLE users$é$ FROM users"
            )
            .is_ok()
        );
        assert!(validate_explainable_sql(SqlDialect::Postgres, "SELECT $é$unclosed").is_err());

        // `REPLACE(...)` string function is allowed, while `REPLACE INTO` statements are rejected.
        for dialect in [
            SqlDialect::Sqlite,
            SqlDialect::Postgres,
            SqlDialect::MySql,
            SqlDialect::Generic,
        ] {
            assert!(
                validate_explainable_sql(dialect, "SELECT REPLACE(name, '-', ' ') FROM users")
                    .is_ok(),
                "expected REPLACE() function to be accepted for {dialect:?}"
            );
            assert!(
                validate_explainable_sql(dialect, "REPLACE INTO users (id) VALUES (1)").is_err(),
                "expected REPLACE INTO to be rejected for {dialect:?}"
            );
        }

        // Nested block comments ONLY on Postgres; SQLite/MySQL end at FIRST `*/`.
        assert!(
            validate_explainable_sql(
                SqlDialect::Postgres,
                "SELECT /* outer /* inner */ ; DROP TABLE users */ 1"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "SELECT /* outer /* inner */ ; DROP TABLE users */ 1"
            )
            .is_err()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::MySql,
                "SELECT /* outer /* inner */ ; DROP TABLE users */ 1"
            )
            .is_err()
        );
    }

    #[test]
    fn explain_validation_rejects_writes_into_locking_truncation_and_unclosed_tokens() {
        for bad in [
            "",
            "   ;  ",
            "SELECT 1;;",
            "SELECT 1; SELECT 2",
            "SELECT 1; DROP TABLE users",
            "DELETE FROM users WHERE id = 1",
            "INSERT INTO users (name) VALUES ('a')",
            "UPDATE users SET name = 'a'",
            "DROP TABLE users",
            "PRAGMA foreign_keys = ON",
            "SET statement_timeout = 0",
            "ATTACH DATABASE ':memory:' AS aux",
            "VACUUM",
            "ANALYZE users",
            "CALL my_proc()",
            "DO $$ BEGIN END $$",
            "EXECUTE plan_1",
            "PREPARE plan_1 AS SELECT 1",
            "DEALLOCATE plan_1",
            "REINDEX TABLE users",
            "CLUSTER users",
            "COPY users TO '/tmp/users.csv'",
            "EXPLAIN SELECT * FROM users",
            "WITH cte AS (SELECT * FROM a) DELETE FROM b WHERE id = 1",
            "WITH deleted AS (DELETE FROM users RETURNING *) SELECT * FROM deleted",
            "WITH cte AS (SELECT 1)",
            "WITH cte AS (SELECT 1) VALUES (1)",
            "SELECT * INTO new_table FROM users",
            "SELECT * FROM users INTO OUTFILE '/tmp/dump.txt'",
            "SELECT * FROM users INTO DUMPFILE '/tmp/dump.bin'",
            "SELECT id INTO @var FROM users",
            "SELECT * FROM users FOR UPDATE",
            "SELECT * FROM users FOR NO KEY UPDATE",
            "SELECT * FROM users FOR SHARE",
            "SELECT * FROM users FOR KEY SHARE",
            "SELECT * FROM users LOCK IN SHARE MODE",
            "SELECT * FROM users WHERE id = 1… [truncated]",
            "SELECT * FROM users WHERE name = 'unclosed",
            "SELECT * FROM users /* unclosed comment",
            "SELECT * FROM \"unclosed",
            "SELECT (1 FROM users",
        ] {
            assert!(
                validate_explainable_sql(SqlDialect::Postgres, bad).is_err(),
                "expected Postgres explain validation to reject: {bad:?}"
            );
        }

        // Unclosed dollar quote on Postgres
        assert!(validate_explainable_sql(SqlDialect::Postgres, "SELECT $tag$unclosed").is_err());
        // Unclosed bracket identifier on SQLite
        assert!(validate_explainable_sql(SqlDialect::Sqlite, "SELECT * FROM [users").is_err());
        // Unclosed escape string on Postgres
        assert!(validate_explainable_sql(SqlDialect::Postgres, r"SELECT E'abc\'").is_err());
    }

    #[test]
    fn summarizes_sql_and_handles_ctes_dialects_and_unicode() {
        assert_eq!(
            summarize_sql("/* auth */ SELECT * FROM \"users\" WHERE id = ?"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("-- write\nINSERT INTO sessions(id, payload) VALUES (?, ?)"),
            ("INSERT", "INSERT sessions".to_owned())
        );
        assert_eq!(
            summarize_sql("UPDATE OR REPLACE `users` SET name = ? WHERE id = ?"),
            ("UPDATE", "UPDATE users".to_owned())
        );
        assert_eq!(
            summarize_sql("DELETE FROM \"public\".\"tokens\" WHERE expired = 1"),
            ("DELETE", "DELETE public.tokens".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) SELECT * FROM b"),
            ("SELECT", "SELECT b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) (SELECT * FROM b)"),
            ("SELECT", "SELECT b".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM [dbo].[users]"),
            ("SELECT", "SELECT dbo.users".to_owned())
        );
        assert_eq!(
            summarize_sql("# mysql comment\nSELECT * FROM items"),
            ("SELECT", "SELECT items".to_owned())
        );
        assert_eq!(
            summarize_sql("/* outer /* inner */ still */ SELECT * FROM accounts"),
            ("SELECT", "SELECT accounts".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT data #>> '{user,name}' FROM profiles"),
            ("SELECT", "SELECT profiles".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM café"),
            ("SELECT", "SELECT café".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM \"my\n  table\""),
            ("SELECT", "SELECT my table".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM (SELECT * FROM users) u"),
            ("SELECT", "SELECT * FROM (SELECT * FROM users) u".to_owned())
        );
        assert_eq!(
            summarize_sql("(SELECT * FROM users) UNION (SELECT * FROM admins)"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("START TRANSACTION"),
            ("TX", "START TRANSACTION".to_owned())
        );
        assert_eq!(summarize_sql("BEGIN;"), ("TX", "BEGIN".to_owned()));
        assert_eq!(
            summarize_sql("/* unclosed comment"),
            ("SQL", "SQL query".to_owned())
        );
        assert_eq!(summarize_sql("   \r\n\t "), ("SQL", "SQL query".to_owned()));
    }

    #[test]
    fn compact_text_and_exact_query_key_behavior() {
        assert_eq!(compact_text("hello", 0), "");
        assert_eq!(compact_text("hello", 1), "…");
        assert_eq!(compact_text("hello", 5), "hello");
        assert_eq!(compact_text("  a   b \n c  ", 10), "a b c");
        assert_eq!(compact_text("abc d e", 5), "abc…");

        let concrete = CapturedQuery::new("sqlite", "sqlite", "SELECT ?", Duration::from_millis(1))
            .with_bindings(vec![CapturedBinding::new("i64", Some("42".to_owned()))]);
        assert_eq!(exact_query_key(&concrete), Some(("SELECT ?", vec!["42"])));

        let opaque = CapturedQuery::new("sqlite", "sqlite", "SELECT ?", Duration::from_millis(1))
            .with_bindings(vec![CapturedBinding::new("Option<i64>", None)]);
        assert_eq!(exact_query_key(&opaque), None);
    }

    #[test]
    fn explain_allows_truncated_suffix_inside_string_literal_but_rejects_trailing_truncation() {
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "SELECT * FROM audit WHERE note = 'first run… [truncated]'"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "SELECT * FROM audit WHERE id = 1… [truncated]"
            )
            .is_err()
        );
    }
}
