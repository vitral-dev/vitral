//! Cheap access lint. This is a text heuristic, not a program analysis.
//!
//! It flags, at file level:
//! - a public `query`, `mutation`, or `httpAction` whose definition has no `access` key
//!   ("missing access"): this is what `VITRAL_ACCESS=enforce` rejects at load time;
//! - a public `action` ("use internalAction"): it is not called from outside and does not load under `enforce`;
//! - a `query` or `mutation` with `access: { custom: … }` whose `args` declares `tenantId` and whose
//!   body never calls `requireMember` (nor an access helper in the same file): the guard for
//!   a `custom` policy belongs in the handler, and `tenantId` in the arguments is chosen by the caller.
//!
//! What it looks at:
//! - `query(...)`, `mutation(...)`, `httpAction(...)`, and `action(...)` at file level.
//!   Nobody calls `internalQuery`, `internalMutation`, or `internalAction` from outside.
//! - The `access` key in the definition object. A definition whose object is not a literal
//!   or that uses a `...spread` is not flagged (whether it has `access` cannot be seen); its shape is
//!   not validated here either: load time does that.
//! - `args: { tenantId: … }` or `args: v.object({ tenantId: … })` written inline (only for the
//!   `custom` rule). An `args` that comes from a variable or a `...spread` is not seen. A
//!   definition that is not at file level (inside a block, a loop, or a function)
//!   is not seen either.
//! - A `requireMember(` call anywhere in the definition, even if it is conditional or
//!   comes after a read: order and path are not checked.
//! - A helper: a file-level `function name(...)` in the same file that calls
//!   `requireMember` or another helper, or that has `// vitral:access-helper — reason` just above it.
//!   A helper in another file, a method, or a `const f = () => …` is not recognized.
//!
//! Output of the `custom` rule: a `// vitral:public — reason` comment just above the
//! definition (or inside it; also above `[export] const x = query(…)`). Without a reason (fewer than 8
//! letters or digits) the marker is another finding. It does not change what runs: it is a comment. The
//! marker does **not** replace `access`: without that key the function is still flagged.
//!
//! Used by `tests/it/access_lint.rs` (CI, on the repo's scenes; `tests/it/access_repo.rs` checks
//! that it flags the same things load does under `enforce`) and by `vitral` at startup, which only warns on
//! stderr: an existing deployment still starts.

use std::fmt;
use std::path::Path;

const PUBLIC_TAG: &str = "vitral:public";
const HELPER_TAG: &str = "vitral:access-helper";
/// Minimum letters or digits in a marker's reason.
const MIN_REASON: usize = 8;

/// Is this reason enough? (at least `MIN_REASON` letters or digits). Used by the lint and by
/// `access::parse`, so there is a single definition.
pub fn reason_ok(reason: &str) -> bool {
    reason.chars().filter(|ch| ch.is_alphanumeric()).count() >= MIN_REASON
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: usize,
    /// `query`, `mutation`, `httpAction`, or `action`; `access-helper` for a marked helper with no reason.
    pub kind: &'static str,
    pub name: String,
    pub message: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {} \"{}\": {}", self.file, self.line, self.kind, self.name, self.message)
    }
}

struct Comment {
    start: usize,
    end: usize,
    text: String,
}

/// The file without comments, strings, or regexes (replaced by spaces, same length, same
/// line breaks), with the comments kept separately.
struct Scanned {
    code: Vec<u8>,
    comments: Vec<Comment>,
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn blank(code: &mut [u8], from: usize, to: usize) {
    for b in &mut code[from..to] {
        if *b != b'\n' {
            *b = b' ';
        }
    }
}

/// End (exclusive) of a string that opens at `i` with `quote`. Stops at a line break.
fn skip_string(b: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == quote => return i + 1,
            b'\n' => return i,
            _ => i += 1,
        }
    }
    b.len()
}

/// Maximum nesting of templates inside templates. Beyond that the file is not scene code: the
/// scanner treats the rest as template instead of recursing until the stack overflows (which
/// cannot be caught).
const MAX_TEMPLATE_NESTING: usize = 64;

/// End (exclusive) of a template whose opening "`" is at `i`.
fn skip_template(b: &[u8], i: usize, nesting: usize) -> usize {
    if nesting > MAX_TEMPLATE_NESTING {
        return b.len();
    }
    let mut i = i + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'`' => return i + 1,
            b'$' if b.get(i + 1) == Some(&b'{') => i = skip_template_expr(b, i + 2, nesting),
            _ => i += 1,
        }
    }
    b.len()
}

/// End (exclusive) of a `${ … }` whose contents start at `i`.
fn skip_template_expr(b: &[u8], mut i: usize, nesting: usize) -> usize {
    let mut depth = 1;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            b'`' => {
                i = skip_template(b, i, nesting + 1);
                continue;
            }
            q @ (b'"' | b'\'') => {
                i = skip_string(b, i, q);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// End (exclusive) of a regex that opens at `i`, or `None` if it does not close on that line.
fn skip_regex(b: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    let mut class = false;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i + 1),
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether a `/` opens a regex (rather than a division), based on what comes before it.
fn regex_allowed(code: &[u8], at: usize) -> bool {
    let mut j = at;
    while j > 0 && code[j - 1].is_ascii_whitespace() {
        j -= 1;
    }
    if j == 0 {
        return true;
    }
    let last = code[j - 1];
    if is_ident(last) {
        let mut k = j;
        while k > 0 && is_ident(code[k - 1]) {
            k -= 1;
        }
        return matches!(&code[k..j], b"return" | b"typeof" | b"case" | b"in" | b"of");
    }
    b"(,=:[!&|?{};+-*%<>~^".contains(&last)
}

fn scan(source: &str) -> Scanned {
    let b = source.as_bytes();
    let mut code = b.to_vec();
    let mut comments = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                let end = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p);
                comments.push(Comment { start: i, end, text: source[i..end].to_string() });
                blank(&mut code, i, end);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = source[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
                comments.push(Comment { start: i, end, text: source[i..end].to_string() });
                blank(&mut code, i, end);
                i = end;
            }
            q @ (b'"' | b'\'') => {
                let end = skip_string(b, i, q);
                blank(&mut code, i + 1, end.saturating_sub(1).max(i + 1));
                i = end;
            }
            b'`' => {
                let end = skip_template(b, i, 0);
                blank(&mut code, i + 1, end.saturating_sub(1).max(i + 1));
                i = end;
            }
            b'/' if regex_allowed(&code, i) => match skip_regex(b, i) {
                Some(end) => {
                    blank(&mut code, i + 1, end - 1);
                    i = end;
                }
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    Scanned { code, comments }
}

fn is_open(c: u8) -> bool {
    matches!(c, b'(' | b'[' | b'{')
}

fn is_close(c: u8) -> bool {
    matches!(c, b')' | b']' | b'}')
}

/// Index of the closing bracket that matches the parenthesis or brace opening at `open`.
fn matching(code: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &c) in code.iter().enumerate().skip(open) {
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn skip_ws(code: &[u8], mut i: usize) -> usize {
    while i < code.len() && code[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// The identifier that starts at `i` (with a word boundary before it), if any.
fn ident_at(code: &[u8], i: usize) -> Option<&str> {
    let &first = code.get(i)?;
    if !is_ident(first) || (i > 0 && is_ident(code[i - 1])) {
        return None;
    }
    let mut end = i;
    while end < code.len() && is_ident(code[end]) {
        end += 1;
    }
    std::str::from_utf8(&code[i..end]).ok()
}

/// Is there a `name(` in `code[from..to]`, with a word boundary and (if `method` is false) no `.`
/// before it? `requireMember` is almost always called as a method (`ctx.auth.requireMember`).
fn calls(code: &[u8], from: usize, to: usize, name: &str, method: bool) -> bool {
    let mut i = from;
    while i < to {
        if let Some(id) = ident_at(code, i) {
            if id == name {
                let mut back = i;
                while back > from && code[back - 1].is_ascii_whitespace() {
                    back -= 1;
                }
                let dotted = back > 0 && code[back - 1] == b'.';
                let declared = code[..i].trim_ascii_end().ends_with(b"function");
                if (method || !dotted) && !declared && code.get(skip_ws(code, i + id.len())) == Some(&b'(') {
                    return true;
                }
            }
            i += id.len();
        } else {
            i += 1;
        }
    }
    false
}

fn line_of(source: &str, offset: usize) -> usize {
    source.as_bytes()[..offset.min(source.len())].iter().filter(|&&c| c == b'\n').count() + 1
}

/// Text of a comment without `//`, `/*`, or `*/`.
fn comment_body(text: &str) -> &str {
    let t = text.strip_prefix("//").unwrap_or(text);
    let t = t.strip_prefix("/*").unwrap_or(t);
    t.strip_suffix("*/").unwrap_or(t)
}

/// Reason written after the `tag` marker in `text` (empty if there is none), or `None` if the
/// comment does not carry the marker.
fn marker_reason<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let body = comment_body(text);
    let mut from = 0;
    while let Some(p) = body[from..].find(tag) {
        let rest = &body[from + p + tag.len()..];
        let next = rest.chars().next();
        let boundary = match next {
            None => true,
            Some(c) if c.is_whitespace() || matches!(c, ':' | '—' | '–') => true,
            Some('-') => rest[1..].chars().next().is_none_or(char::is_whitespace),
            _ => false,
        };
        if boundary {
            let line = rest.lines().next().unwrap_or("");
            return Some(line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '—' | '–' | '-')));
        }
        from += p + tag.len();
    }
    None
}

enum Marker {
    None,
    Reasoned,
    /// The marker is there, with no reason.
    Bare,
}

/// The comments inside `code[start..=end]` and those right before `start` (only whitespace
/// in between), from nearest to farthest.
fn marker_comments(sc: &Scanned, start: usize, end: usize) -> Vec<&Comment> {
    let mut found: Vec<&Comment> = sc.comments.iter().filter(|c| c.start >= start && c.end <= end + 1).collect();
    let mut pos = start;
    // Comments are already blanked out in `code`, so a whole multi-line block counts as
    // "only whitespace".
    while let Some(c) = sc
        .comments
        .iter()
        .rev()
        .find(|c| c.end <= pos && sc.code[c.end..pos].iter().all(u8::is_ascii_whitespace))
    {
        found.push(c);
        pos = c.start;
    }
    found
}

/// Does a comment inside `code[start..=end]`, or right before `start` (only whitespace in
/// between), carry `tag`?
fn marker(sc: &Scanned, tag: &str, start: usize, end: usize) -> Marker {
    let mut found = Marker::None;
    for c in marker_comments(sc, start, end) {
        if let Some(reason) = marker_reason(&c.text, tag) {
            if reason_ok(reason) {
                found = Marker::Reasoned;
            } else if matches!(found, Marker::None) {
                found = Marker::Bare;
            }
        }
    }
    found
}

/// The reason of the `tag` marker (the first one with a sufficient reason), if any.
fn marker_text(sc: &Scanned, tag: &str, start: usize, end: usize) -> Option<String> {
    marker_comments(sc, start, end)
        .into_iter()
        .filter_map(|c| marker_reason(&c.text, tag))
        .find(|reason| reason_ok(reason))
        .map(|reason| reason.trim().trim_end_matches("*/").trim().to_string())
}

struct Helper {
    name: String,
    /// Where it starts (including `async` if present) and its body `{ … }`.
    start: usize,
    body: (usize, usize),
    access: bool,
}

/// Index (exclusive) of the last non-whitespace byte before `end`.
fn back_ws(code: &[u8], mut end: usize) -> usize {
    end = end.min(code.len());
    while end > 0 && code[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

/// Where the word `word` ending at `end` starts (no whitespace in between), with a word
/// boundary before it.
fn word_ending_at(code: &[u8], end: usize, word: &str) -> Option<usize> {
    let start = end.checked_sub(word.len())?;
    (&code[start..end] == word.as_bytes() && (start == 0 || !is_ident(code[start - 1]))).then_some(start)
}

/// Start of the `export` (or `export default`) statement in front of `start`, if any.
fn with_export(code: &[u8], start: usize) -> usize {
    let mut end = back_ws(code, start);
    if let Some(at) = word_ending_at(code, end, "default") {
        end = back_ws(code, at);
    }
    word_ending_at(code, end, "export").unwrap_or(start)
}

/// Start of `[export] const|let|var name[: type] = ` if the call at `at` is what gets assigned;
/// otherwise `at`. This way the marker above `export const x = query(…)` is seen.
fn statement_start(code: &[u8], at: usize) -> usize {
    let eq = back_ws(code, at);
    if eq == 0 || code[eq - 1] != b'=' {
        return at;
    }
    // Walk back to the keyword without crossing the end of the previous statement.
    for k in (0..eq - 1).rev() {
        if matches!(code[k], b';' | b'{' | b'}' | b'=' | b'(' | b')') {
            break;
        }
        if is_ident(code[k]) && code.get(k + 1).is_none_or(|&n| !is_ident(n)) {
            for kw in ["const", "let", "var"] {
                if let Some(start) = word_ending_at(code, k + 1, kw) {
                    return with_export(code, start);
                }
            }
        }
    }
    at
}

/// Skips the `<…>` (type parameters) starting at `i`; the `>` of an arrow `=>` does not close it.
fn skip_angles(code: &[u8], i: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, &c) in code.iter().enumerate().skip(i) {
        match c {
            b'<' => depth += 1,
            b'>' if j > 0 && code[j - 1] == b'=' => {}
            b'>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The `{` brace that opens the body of a function whose parameters close at `params_end`. With a
/// return type (`): Promise<{ a: number }> {`), braces that are literal types are skipped.
fn body_brace(code: &[u8], params_end: usize) -> Option<usize> {
    let mut i = skip_ws(code, params_end + 1);
    if code.get(i) != Some(&b':') {
        return (code.get(i) == Some(&b'{')).then_some(i);
    }
    i += 1;
    let mut angles = 0usize;
    while i < code.len() {
        match code[i] {
            b'(' | b'[' => i = matching(code, i)?,
            b'<' => angles += 1,
            b'>' if code[i - 1] != b'=' => angles = angles.saturating_sub(1),
            b';' => return None,
            b'{' => {
                let p = back_ws(code, i);
                let literal = angles > 0
                    || (p > 0 && matches!(code[p - 1], b':' | b'|' | b'&' | b',' | b'<'))
                    || (p > 1 && &code[p - 2..p] == b"=>");
                if !literal {
                    return Some(i);
                }
                i = matching(code, i)?;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Body of a `function name(…) { … }` that starts with `function` at `i`, and its name.
fn function_decl(code: &[u8], i: usize) -> Option<(String, usize, usize)> {
    let after = skip_ws(code, i + "function".len());
    let after = if code.get(after) == Some(&b'*') { skip_ws(code, after + 1) } else { after };
    let name = ident_at(code, after)?.to_string();
    let mut open = skip_ws(code, after + name.len());
    if code.get(open) == Some(&b'<') {
        open = skip_ws(code, skip_angles(code, open)?);
    }
    if code.get(open) != Some(&b'(') {
        return None;
    }
    let params_end = matching(code, open)?;
    let brace = body_brace(code, params_end)?;
    Some((name, brace, matching(code, brace)?))
}

enum Def {
    Public { kind: &'static str },
    /// `internalQuery`, `internalMutation`, `internalAction`: nobody calls them from outside.
    Skipped,
}

fn definition(name: &str) -> Option<Def> {
    match name {
        "query" => Some(Def::Public { kind: "query" }),
        "mutation" => Some(Def::Public { kind: "mutation" }),
        "httpAction" => Some(Def::Public { kind: "httpAction" }),
        "action" => Some(Def::Public { kind: "action" }),
        "internalQuery" | "internalMutation" | "internalAction" => Some(Def::Skipped),
        _ => None,
    }
}

/// What the definition says about `access`.
enum Declared {
    /// No `access` key.
    Missing,
    /// `access: { custom: … }`.
    Custom,
    /// Any other declaration (load time checks its shape).
    Other,
    /// Whether it has `access` cannot be seen (a `...spread`, or the object is not a literal).
    Unknown,
}

/// Is `i` the position of the `key:` key (or `key,` / `key }` in shorthand form, or a quoted
/// `"key":`) of the definition object? Returns where what follows `key:` starts; the shorthand
/// form returns `None` inside. `source` is the original text: in `code` the contents of a
/// string are blanked out.
fn key_value_at(code: &[u8], source: &str, i: usize, key: &str) -> Option<Option<usize>> {
    let key_position = |at: usize| matches!(code[back_ws(code, at).saturating_sub(1)], b'{' | b',');
    if let Some(&q @ (b'"' | b'\'')) = code.get(i) {
        let end = i + 1 + key.len();
        let quoted = source.as_bytes().get(i + 1..end) == Some(key.as_bytes())
            && source.as_bytes().get(end) == Some(&q);
        let colon = skip_ws(code, end + 1);
        return (quoted && key_position(i) && code.get(colon) == Some(&b':'))
            .then(|| Some(skip_ws(code, colon + 1)));
    }
    if ident_at(code, i) != Some(key) || !key_position(i) {
        return None;
    }
    let next = skip_ws(code, i + key.len());
    match code.get(next) {
        Some(b':') => Some(Some(skip_ws(code, next + 1))),
        Some(b',') | Some(b'}') => Some(None),
        _ => None,
    }
}

fn declared_access(sc: &Scanned, source: &str, open: usize, close: usize) -> Declared {
    let code = &sc.code;
    let mut depth = 0i32;
    let mut object = false;
    let mut spread = false;
    let mut i = open;
    while i < close {
        let c = code[i];
        if is_open(c) {
            depth += 1;
            object |= depth == 2 && c == b'{';
        } else if is_close(c) {
            depth -= 1;
        } else if depth == 2 {
            if code[i..].starts_with(b"...") {
                spread = true;
            } else if let Some(value) = key_value_at(code, source, i, "access") {
                return match value {
                    Some(at) if code.get(at) == Some(&b'{') => match matching(code, at) {
                        Some(end) if has_key(sc, source, at, end, "custom") => Declared::Custom,
                        _ => Declared::Other,
                    },
                    _ => Declared::Other,
                };
            }
        }
        i += 1;
    }
    if spread || !object { Declared::Unknown } else { Declared::Missing }
}

/// The string literal that is the value of `key` at the top level of the definition object.
fn string_field(sc: &Scanned, source: &str, open: usize, close: usize, key: &str) -> Option<String> {
    let code = &sc.code;
    let mut depth = 0i32;
    for i in open..close {
        let c = code[i];
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        } else if depth == 2
            && let Some(Some(at)) = key_value_at(code, source, i, key)
            && let Some(&q @ (b'"' | b'\'')) = code.get(at)
        {
            let end = skip_string(source.as_bytes(), at, q);
            return source.get(at + 1..end.saturating_sub(1)).map(str::to_string);
        }
    }
    None
}

/// The name the engine registers the route under: `http:<METHOD> <path>` (with `*` if it is a prefix).
fn http_name(sc: &Scanned, source: &str, open: usize, close: usize) -> String {
    let method = string_field(sc, source, open, close, "method").unwrap_or_default().to_uppercase();
    let (path, star) = match string_field(sc, source, open, close, "pathPrefix") {
        Some(prefix) => (prefix, "*"),
        None => (string_field(sc, source, open, close, "path").unwrap_or_default(), ""),
    };
    format!("http:{method} {path}{star}")
}

/// The `{` of the fields object after `args:` in `code[at..]`: `{ … }` or `v.object({ … })`.
fn args_object(code: &[u8], at: usize) -> Option<usize> {
    let obj = skip_ws(code, at);
    if code.get(obj) == Some(&b'{') {
        return Some(obj);
    }
    let mut j = obj;
    for part in ["v", ".", "object", "("] {
        j = skip_ws(code, j);
        if !code[j.min(code.len())..].starts_with(part.as_bytes()) {
            return None;
        }
        j += part.len();
    }
    let obj = skip_ws(code, j);
    (code.get(obj) == Some(&b'{')).then_some(obj)
}

/// Does the definition object `open..=close` declare `args: { …, tenantId: … }` inline?
fn declares_tenant_id(sc: &Scanned, source: &str, open: usize, close: usize) -> bool {
    let code = &sc.code;
    let mut depth = 0i32;
    let mut i = open;
    while i < close {
        let c = code[i];
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        } else if depth == 2 && ident_at(code, i) == Some("args") {
            // Only the definition's `args:` key; a stray `args` (`handler: args => …`) is skipped.
            let key_position = matches!(code[back_ws(code, i).saturating_sub(1)], b'{' | b',');
            let colon = skip_ws(code, i + "args".len());
            if key_position && code.get(colon) == Some(&b':') {
                let Some(obj) = args_object(code, colon + 1) else { return false };
                let Some(end) = matching(code, obj) else { return false };
                return has_key(sc, source, obj, end, "tenantId");
            }
        }
        i += 1;
    }
    false
}

/// Does the object `open..=close` have the key `key` at its top level (quoted or not)?
fn has_key(sc: &Scanned, source: &str, open: usize, close: usize, key: &str) -> bool {
    let code = &sc.code;
    let mut depth = 0i32;
    for i in open..close {
        let c = code[i];
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        } else if depth == 1 {
            let (len, quoted) = match c {
                b'"' | b'\'' => (key.len() + 2, true),
                _ => (key.len(), false),
            };
            let ok = if quoted {
                source.get(i + 1..i + 1 + key.len()) == Some(key) && source.as_bytes().get(i + 1 + key.len()) == Some(&c)
            } else {
                ident_at(code, i) == Some(key)
            };
            if ok && code.get(skip_ws(code, i + len)) == Some(&b':') {
                let mut back = i;
                while back > open + 1 && code[back - 1].is_ascii_whitespace() {
                    back -= 1;
                }
                if matches!(code[back - 1], b'{' | b',') {
                    return true;
                }
            }
        }
    }
    false
}

/// Name of the definition: the string that follows the parenthesis.
fn def_name(source: &str, code: &[u8], open: usize) -> String {
    let at = skip_ws(code, open + 1);
    match code.get(at) {
        Some(&q @ (b'"' | b'\'')) => {
            let end = skip_string(source.as_bytes(), at, q);
            source.get(at + 1..end.saturating_sub(1)).unwrap_or("?").to_string()
        }
        _ => "?".to_string(),
    }
}

fn missing_message(kind: &str, has_tenant: bool) -> String {
    let fix = if kind == "httpAction" {
        "add access: { public: \"reason\" } (signed webhook), \"user\" or \"project\""
    } else if has_tenant {
        "takes tenantId; if its handler already calls requireMember(args.tenantId), add access: \"member\""
    } else {
        "if a user credential is enough, add access: \"user\"; if it is open on purpose, access: { public: \"reason\" }"
    };
    format!("missing access: {fix}")
}

/// (kind, where the statement starts, the call's name, its closing bracket)
type Def4 = (&'static str, usize, usize, usize);

/// The public definitions (`query`, `mutation`, `httpAction`, `action`) and the helpers
/// (file-level `function`s) of an already scanned file.
fn collect(code: &[u8]) -> (Vec<Helper>, Vec<Def4>) {
    let mut helpers: Vec<Helper> = Vec::new();
    let mut defs: Vec<Def4> = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < code.len() {
        let c = code[i];
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        }
        let id = if depth == 0 { ident_at(code, i) } else { None };
        let Some(id) = id else {
            i += 1;
            continue;
        };
        let before = code[..i].trim_ascii_end();
        // `ctx.db.query(`, `function query(`: not a scene definition.
        let dotted = before.ends_with(b".") || before.ends_with(b"function");
        let open = skip_ws(code, i + id.len());
        let called = !dotted && code.get(open) == Some(&b'(');
        match definition(id) {
            Some(def) if called => {
                if let Some(close) = matching(code, open) {
                    if let Def::Public { kind } = def {
                        defs.push((kind, statement_start(code, i), i, close));
                    }
                    // The rest of the definition is at depth > 0: it is skipped whole.
                    i = close + 1;
                    continue;
                }
            }
            _ => {}
        }
        if id == "function"
            && let Some((name, from, to)) = function_decl(code, i)
        {
            let start = word_ending_at(code, before.len(), "async").unwrap_or(i);
            let start = with_export(code, start);
            helpers.push(Helper { name, start, body: (from, to), access: false });
        }
        i += id.len();
    }
    (helpers, defs)
}

/// Checks a scene's code. `file` is only used to name the findings.
pub fn check_source(file: &str, source: &str) -> Vec<Finding> {
    let sc = scan(source);
    let code = &sc.code;
    let (mut helpers, defs) = collect(code);
    let mut findings = Vec::new();

    // A helper grants access if it carries the marker, calls `requireMember`, or calls another helper.
    for h in &mut helpers {
        match marker(&sc, HELPER_TAG, h.start, h.start) {
            Marker::Reasoned => h.access = true,
            Marker::Bare => findings.push(Finding {
                file: file.to_string(),
                line: line_of(source, h.start),
                kind: "access-helper",
                name: h.name.clone(),
                message: format!("`// {HELPER_TAG}` has no reason; write why this function checks access"),
            }),
            Marker::None => h.access = calls(code, h.body.0, h.body.1, "requireMember", true),
        }
    }
    loop {
        let granted: Vec<String> = helpers.iter().filter(|h| h.access).map(|h| h.name.clone()).collect();
        let mut changed = false;
        for h in helpers.iter_mut().filter(|h| !h.access) {
            if granted.iter().any(|g| calls(code, h.body.0, h.body.1, g, false)) {
                h.access = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for (kind, stmt, start, close) in defs {
        let open = skip_ws(code, start + kind.len());
        let name = match kind {
            "httpAction" => http_name(&sc, source, open, close),
            _ => def_name(source, code, open),
        };
        let line = line_of(source, start);
        let finding = |message: String| Finding { file: file.to_string(), line, kind, name: name.clone(), message };
        if kind == "action" {
            findings.push(finding(
                "public action: cannot be called from outside and does not load under enforce; change it to internalAction".to_string(),
            ));
            continue;
        }
        match declared_access(&sc, source, open, close) {
            Declared::Missing => {
                findings.push(finding(missing_message(kind, declares_tenant_id(&sc, source, open, close))));
                continue;
            }
            Declared::Custom => {}
            Declared::Other | Declared::Unknown => continue,
        }
        if !declares_tenant_id(&sc, source, open, close) {
            continue;
        }
        let checked = calls(code, open, close, "requireMember", true)
            || helpers.iter().any(|h| h.access && calls(code, open, close, &h.name, false));
        match marker(&sc, PUBLIC_TAG, stmt, close) {
            Marker::Reasoned => {}
            Marker::Bare => findings.push(finding(format!(
                "`// {PUBLIC_TAG}` has no reason; write why it does not need requireMember"
            ))),
            Marker::None if checked => {}
            Marker::None => findings.push(finding(format!(
                "access custom with tenantId in args and no ctx.auth.requireMember; \
                 call it (or a helper marked `// {HELPER_TAG} — reason`) or mark the function with `// {PUBLIC_TAG} — reason`"
            ))),
        }
    }
    findings.sort_by_key(|f| f.line);
    findings
}

/// The code of `code[from..to]` (without comments or string contents) with no whitespace, to find
/// a pattern written in several ways (`tenantId === null`, `tenantId===null`).
fn compact(code: &[u8], from: usize, to: usize) -> String {
    let text: Vec<u8> = code[from..to.min(code.len())].iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    String::from_utf8_lossy(&text).into_owned()
}

/// Does the code of `code[from..to]` compare `kind !== "server"` (or `!=`)? The literal is read from
/// the original text: in `code` the contents of strings are blanked out.
fn compares_kind_to_server(code: &[u8], source: &str, from: usize, to: usize) -> bool {
    let mut i = from;
    while i < to {
        let Some(id) = ident_at(code, i) else {
            i += 1;
            continue;
        };
        if id == "kind" {
            let at = skip_ws(code, i + id.len());
            let op = if code[at..].starts_with(b"!==") {
                3
            } else if code[at..].starts_with(b"!=") {
                2
            } else {
                0
            };
            let lit = skip_ws(code, at + op);
            if op > 0 && matches!(code.get(lit), Some(b'"' | b'\'')) {
                let end = skip_string(source.as_bytes(), lit, code[lit]);
                if source.get(lit + 1..end.saturating_sub(1)) == Some("server") {
                    return true;
                }
            }
        }
        i += id.len();
    }
    false
}

/// The arguments (byte ranges) of the call whose `(` is at `open`, split on top-level
/// commas.
fn call_args(code: &[u8], open: usize) -> Vec<(usize, usize)> {
    let Some(close) = matching(code, open) else { return Vec::new() };
    let mut out = Vec::new();
    let (mut depth, mut from) = (0i32, open + 1);
    for (i, &c) in code.iter().enumerate().take(close).skip(open + 1) {
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        } else if depth == 0 && c == b',' {
            out.push((from, i));
            from = i + 1;
        }
    }
    if code[from..close].iter().any(|b| !b.is_ascii_whitespace()) {
        out.push((from, close));
    }
    out
}

/// The string literals in `source[from..to]` (the value of `role: "x"` or `role: ["x", "y"]`).
fn string_literals(source: &str, from: usize, to: usize) -> Vec<String> {
    let b = source.as_bytes();
    let (mut out, mut i) = (Vec::new(), from);
    while i < to {
        if matches!(b[i], b'"' | b'\'') {
            let end = skip_string(b, i, b[i]);
            out.push(source[i + 1..end.saturating_sub(1).max(i + 1)].to_string());
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// From the first `requireMember(` call in `code[from..to]`: `None` if there is none; otherwise
/// `Some(roles)`, with `Some(vec![])` for "no options" and `Err(())` if the shape cannot be read.
fn require_member_roles(sc: &Scanned, source: &str, from: usize, to: usize) -> Option<Result<Vec<String>, ()>> {
    let code = &sc.code;
    let mut i = from;
    while i < to {
        let Some(id) = ident_at(code, i) else {
            i += 1;
            continue;
        };
        let open = skip_ws(code, i + id.len());
        let dotted = code[..i].trim_ascii_end().ends_with(b".");
        if id == "requireMember" && dotted && code.get(open) == Some(&b'(') {
            let args = call_args(code, open);
            let tenant = args.first().map(|&(a, b)| source[a..b].trim());
            if !matches!(tenant, Some("args.tenantId" | "tenantId")) {
                return Some(Err(()));
            }
            let Some(&(a, b)) = args.get(1) else { return Some(Ok(Vec::new())) };
            // `{ role: … }` with a literal value (a string or an array of strings).
            let Some(obj) = (a..b).find(|&k| code[k] == b'{') else { return Some(Err(())) };
            let Some(end) = matching(code, obj) else { return Some(Err(())) };
            let shorthand = (obj + 1..end).any(|k| key_value_at(code, source, k, "role").is_some());
            let Some(value) = (obj + 1..end).find_map(|k| key_value_at(code, source, k, "role").flatten()) else {
                // Shorthand `{ role }` cannot be read; without `role`, other options do not change the suggestion.
                return Some(if shorthand { Err(()) } else { Ok(Vec::new()) });
            };
            let value_end = match code.get(value) {
                Some(b'[') => matching(code, value).map(|e| e + 1),
                Some(b'"' | b'\'') => Some(skip_string(source.as_bytes(), value, code[value])),
                _ => None,
            };
            return Some(match value_end {
                Some(e) => {
                    let roles = string_literals(source, value, e);
                    if roles.is_empty() { Err(()) } else { Ok(roles) }
                }
                None => Err(()),
            });
        }
        i += id.len();
    }
    None
}

/// Is there a `tenantId === null` (compacted code, no whitespace), with none of them part of an `||`
/// chain? A `key.tenantId === null || key.tenantId === tenantId` is the `requireSelf` guard: it lets
/// a user through another way, and `"project"` would shut them out.
fn only_project_key_check(text: &str) -> bool {
    const NEEDLE: &str = "tenantId===null";
    let mut found = false;
    for (at, _) in text.match_indices(NEEDLE) {
        let receiver = text[..at].trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '?' | '(' | ')'));
        if receiver.ends_with("||") || text[at + NEEDLE.len()..].starts_with("||") {
            return false;
        }
        found = true;
    }
    found
}

/// Which `access` the code of each public scene function suggests (by registered name).
/// Text to paste only: the lint does not rewrite the file. A function with nothing to suggest
/// is left out of the list. Heuristic (see the module header):
///
/// | The handler… | Suggestion |
/// |---|---|
/// | carries `// vitral:public — reason` | `{ custom: "reason" }` |
/// | calls `requireMember(args.tenantId)` with no options | `"member"` |
/// | calls it with a literal `{ role: … }` | `{ role: [...] }` |
/// | compares `serverKey().tenantId === null` (not in an `||` chain) and does not call `getUserIdentity` | `"project"` |
/// | compares `kind !== "server"` | `"server"` |
/// | is a public `action` | `internalAction` |
/// | is an `httpAction` that calls `ctx.crypto.hmacSha256` | `{ public: "signed webhook" }` |
pub fn suggest(source: &str) -> Vec<(String, String)> {
    let sc = scan(source);
    let code = &sc.code;
    let (_, defs) = collect(code);
    let mut out = Vec::new();
    for (kind, stmt, start, close) in defs {
        let open = skip_ws(code, start + kind.len());
        let name = match kind {
            "httpAction" => http_name(&sc, source, open, close),
            _ => def_name(source, code, open),
        };
        let text = compact(code, open, close + 1);
        let suggestion = if kind == "action" {
            Some("internalAction (a public action cannot be called from outside)".to_string())
        } else if let Some(reason) = marker_text(&sc, PUBLIC_TAG, stmt, close) {
            Some(format!("access: {{ custom: {reason:?} }} (the guard goes in the handler; marked `{PUBLIC_TAG}`)"))
        } else if kind == "httpAction" {
            calls(code, open, close, "hmacSha256", true)
                .then(|| "access: { public: \"signed webhook\" } (the handler checks the signature)".to_string())
        } else {
            match require_member_roles(&sc, source, open, close) {
                Some(Ok(roles)) if roles.is_empty() => Some("access: \"member\"".to_string()),
                Some(Ok(roles)) => {
                    let list: Vec<String> = roles.iter().map(|r| format!("{r:?}")).collect();
                    Some(format!("access: {{ role: [{}] }}", list.join(", ")))
                }
                Some(Err(())) => Some("requireMember is called in a shape that cannot be read; pick member or role by hand".to_string()),
                None if calls(code, open, close, "serverKey", true)
                    && !calls(code, open, close, "getUserIdentity", true)
                    && only_project_key_check(&text) =>
                {
                    Some("access: \"project\" (only the project-wide key)".to_string())
                }
                None if compares_kind_to_server(code, source, open, close) => {
                    Some("access: \"server\"".to_string())
                }
                None => None,
            }
        };
        if let Some(suggestion) = suggestion {
            out.push((name, suggestion));
        }
    }
    out
}

/// The names a scene declares at file level (`function`, `class`, `const`, `let`, and
/// `var`), with their line. All of a deployment's scenes are joined into a single block: a
/// `const`/`let`/`class` repeated across files aborts loading, and a repeated `function` hides the
/// earlier one silently (see "A single namespace" in `docs/operations/access.md`). It does not see destructuring
/// (`const { a } = …`) or several declarations in one (`const a = 1, b = 2`).
pub fn top_level_names(source: &str) -> Vec<(String, usize)> {
    let sc = scan(source);
    let code = &sc.code;
    let mut names = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < code.len() {
        let c = code[i];
        if is_open(c) {
            depth += 1;
        } else if is_close(c) {
            depth -= 1;
        }
        let Some(id) = (if depth == 0 { ident_at(code, i) } else { None }) else {
            i += 1;
            continue;
        };
        let dotted = code[..i].trim_ascii_end().ends_with(b".");
        if !dotted && matches!(id, "function" | "class" | "const" | "let" | "var") {
            let mut at = skip_ws(code, i + id.len());
            if id == "function" && code.get(at) == Some(&b'*') {
                at = skip_ws(code, at + 1);
            }
            if let Some(name) = ident_at(code, at) {
                names.push((name.to_string(), line_of(source, at)));
            }
        }
        i += id.len();
    }
    names
}

/// The result of checking a scenes directory.
#[derive(Debug, Default)]
pub struct DirReport {
    pub findings: Vec<Finding>,
    /// Files that could not be checked (unreadable, not UTF-8, or the lint failed on them).
    pub skipped: Vec<String>,
}

/// The top-level `*.ts` files in `dir` (the ones the engine loads, excluding `*.d.ts`), sorted by name.
fn scene_files(dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|err| format!("cannot read {}: {err}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.ends_with(".ts") && !name.ends_with(".d.ts")
        })
        .collect();
    files.sort();
    Ok(files)
}

/// `access` suggestions (registered name → text) for every scene in `dir`. A file that cannot be
/// read, or that the lint fails on, contributes no suggestions but does not drop the others'.
pub fn suggest_dir(dir: &Path) -> Result<std::collections::HashMap<String, String>, String> {
    let mut out = std::collections::HashMap::new();
    for path in scene_files(dir)? {
        let Ok(source) = std::fs::read_to_string(&path) else { continue };
        if let Ok(found) = std::panic::catch_unwind(|| suggest(&source)) {
            out.extend(found);
        }
    }
    Ok(out)
}

/// Checks the top-level `*.ts` files in `dir` (the ones the engine loads, excluding `*.d.ts`). A file
/// that cannot be read is skipped and listed in `skipped`: it does not drop the others' findings.
pub fn check_dir(dir: &Path) -> Result<DirReport, String> {
    let files = scene_files(dir)?;
    let mut report = DirReport::default();
    for path in files {
        let shown = path.display().to_string();
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => {
                report.skipped.push(format!("{shown}: {err}"));
                continue;
            }
        };
        match std::panic::catch_unwind(|| check_source(&shown, &source)) {
            Ok(found) => report.findings.extend(found),
            Err(_) => report.skipped.push(format!("{shown}: the lint failed while reviewing it")),
        }
    }
    Ok(report)
}

/// Startup warning: writes the findings to stderr and carries on. It never fails or panics:
/// the warning must not be what stops the process.
pub fn warn_dir(dir: &Path) {
    let Ok(Ok(report)) = std::panic::catch_unwind(|| check_dir(dir)) else { return };
    if !report.skipped.is_empty() {
        eprintln!(
            "vitral: warning: the access lint did not review {} file(s): {}",
            report.skipped.len(),
            report.skipped.join("; ")
        );
    }
    if report.findings.is_empty() {
        return;
    }
    eprintln!(
        "vitral: warning: {} access finding(s) in the scenes (every public query, mutation, and httpAction declares \
         access, and tenantId in the arguments is not access control; see docs/operations/access.md):",
        report.findings.len()
    );
    for finding in &report.findings {
        eprintln!("vitral:   {finding}");
    }
}

#[cfg(test)]
mod tests {
    #![allow(non_snake_case)]
    use super::*;

    fn lint(source: &str) -> Vec<Finding> {
        check_source("t.ts", source)
    }

    fn suggestion(source: &str, name: &str) -> Option<String> {
        suggest(source).into_iter().find(|(n, _)| n == name).map(|(_, text)| text)
    }

    #[test]
    fn suggest_reads_role_literal_and_does_not_invent_the_rest() {
        let src = r#"
mutation("a", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  await ctx.auth.requireMember(args.tenantId, { role: ["admin", "owner"] });
} });
mutation("b", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  await ctx.auth.requireMember(args.tenantId, { role });
} });
mutation("c", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  await ctx.auth.requireMember(args.tenantId, { role: ROLE });
} });
mutation("d", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  // requireMember(args.tenantId) without actually calling it: the comment does not count
  return 1;
} });
mutation("e", { args: {}, handler: async (ctx, args) => {
  const t = "kind !== 'server'";
  return t;
} });
"#;
        assert_eq!(suggestion(src, "a").unwrap(), r#"access: { role: ["admin", "owner"] }"#);
        for name in ["b", "c"] {
            assert!(suggestion(src, name).unwrap().contains("by hand"), "{name}");
        }
        assert_eq!(suggestion(src, "d"), None);
        // Text that looks like the comparison is not the comparison.
        assert_eq!(suggestion(src, "e"), None);
    }

    #[test]
    fn suggest_does_not_suggest_project_if_the_guard_lets_a_user_through() {
        let src = r#"
mutation("only", { args: {}, handler: async (ctx, args) => {
  const key = ctx.auth.serverKey();
  if (key === null || key.tenantId !== null) throw new Error("no");
  if (key.tenantId === null) return 1;
} });
mutation("chain", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  const key = ctx.auth.serverKey();
  if (key !== null) { if (key.tenantId === null || key.tenantId === args.tenantId) return 1; throw new Error("no"); }
} });
mutation("chain2", { args: { tenantId: v.string() }, handler: async (ctx, args) => {
  const key = ctx.auth.serverKey();
  if (key !== null && (args.tenantId === "x" || key.tenantId===null)) return 1;
} });
mutation("user", { args: {}, handler: async (ctx, args) => {
  const key = ctx.auth.serverKey();
  if (key !== null) { if (key.tenantId === null) return 1; throw new Error("no"); }
  const me = await ctx.auth.getUserIdentity();
  if (me === null) throw new Error("no");
} });
"#;
        assert!(suggestion(src, "only").unwrap().contains(r#"access: "project""#));
        for name in ["chain", "chain2", "user"] {
            assert_eq!(suggestion(src, name), None, "{name}");
        }
    }

    #[test]
    fn recognizes_quoted_access_key() {
        for key in [r#""access""#, "'access'"] {
            let src = format!("query(\"q\", {{ {key}: \"member\", args: {{ tenantId: v.string() }}, handler: async () => 1 }});");
            assert!(lint(&src).is_empty(), "{key}: {:?}", lint(&src));
        }
        let src = r#"query("q", { "access": { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 1 });"#;
        assert_eq!(lint(src).len(), 1, "{:?}", lint(src));
        let src = r#"query("q", { "accessory": "member", args: { tenantId: v.string() }, handler: async () => 1 });"#;
        assert_eq!(lint(src).len(), 1, "{:?}", lint(src));
    }

    #[test]
    fn flags_query_with_tenant_id_without_requireMember() {
        let found = lint(
            r#"query("listTasks", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => ctx.db.query("tasks").where({ tenantId: args.tenantId }).list(),
});"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].name.as_str(), found[0].line), ("query", "listTasks", 1));
        assert!(found[0].to_string().starts_with("t.ts:1: query \"listTasks\""), "{}", found[0]);
    }

    #[test]
    fn flags_mutation_and_quoted_key() {
        let found = lint(
            r#"mutation('addTask', { access: { custom: "lint test case" },
  args: { "tenantId": v.string(), title: v.string() },
  handler: async (ctx, args) => { await ctx.db.insert("tasks", args); },
});"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].name.as_str()), ("mutation", "addTask"));
    }

    #[test]
    fn passes_with_requireMember() {
        let found = lint(
            r#"query("listTasks", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return [];
  },
});
mutation("addTask", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, { tenantId }) => {
    await ctx.auth.requireMember(tenantId, { role: "admin" });
  },
});"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn passes_with_marker_and_its_reason() {
        let before = lint(
            r#"// vitral:public — open catalog, no customer data
query("catalog", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => [],
});"#,
        );
        assert!(before.is_empty(), "{before:?}");
        let inside = lint(
            r#"mutation("ping", { access: { custom: "lint test case" },
  // vitral:public — the mutation only counts anonymous visits
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {},
});"#,
        );
        assert!(inside.is_empty(), "{inside:?}");
        let block = lint(
            r#"/* long note
   vitral:public — called without a session from the landing page */
query("hits", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 1 });"#,
        );
        assert!(block.is_empty(), "{block:?}");
    }

    #[test]
    fn marker_counts_on_any_line_of_attached_comment_block() {
        for source in [
            "// Explains something long.\n// vitral:public — open to everyone by design\n// And another line follows.\n",
            "// vitral:public — open to everyone by design\n// Explains something long.\n// And it goes on.\n",
            "// Explains something long.\n// And it goes on.\n// vitral:public — open to everyone by design\n",
        ] {
            let found = lint(&format!(
                "{source}query(\"q\", {{ access: {{ custom: \"lint test case\" }}, args: {{ tenantId: v.string() }}, handler: async () => 1 }});"
            ));
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }

    #[test]
    fn marker_without_reason_is_a_finding() {
        for comment in ["// vitral:public", "// vitral:public — ok", "// vitral:public -"] {
            let found = lint(&format!(
                "{comment}\nquery(\"q\", {{ access: {{ custom: \"lint test case\" }}, args: {{ tenantId: v.string() }}, handler: async () => 1 }});"
            ));
            assert_eq!(found.len(), 1, "{comment}: {found:?}");
            assert!(found[0].message.contains("no reason"), "{}", found[0]);
        }
    }

    #[test]
    fn marker_of_another_definition_does_not_count() {
        let found = lint(
            r#"// vitral:public — the first one is public
query("a", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 1 });

query("b", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 2 });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "b");
    }

    #[test]
    fn ignores_internal_functions() {
        let found = lint(
            r#"internalQuery("a", { args: { tenantId: v.string() }, handler: async () => 1 });
internalMutation("b", { args: { tenantId: v.string() }, handler: async () => 1 });
internalAction("c", { args: { tenantId: v.string() }, handler: async () => 1 });"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn flags_public_function_without_access_with_or_without_tenant_id() {
        let found = lint(
            r#"query("a", { args: { tenantId: v.string() }, handler: async () => 1 });
mutation("b", { args: { text: v.string() }, handler: async () => 1 });
query("c", { args: {}, handler: async () => 1 });"#,
        );
        let names: Vec<_> = found.iter().map(|f| (f.kind, f.name.as_str())).collect();
        assert_eq!(names, [("query", "a"), ("mutation", "b"), ("query", "c")], "{found:?}");
        assert!(found.iter().all(|f| f.message.starts_with("missing access")), "{found:?}");
        assert!(found[0].message.contains("access: \"member\""), "{}", found[0]);
        assert!(found[2].message.contains("access: \"user\""), "{}", found[2]);
    }

    #[test]
    fn function_with_access_passes_whatever_the_mode() {
        let found = lint(
            r#"query("a", { args: { tenantId: v.string() }, access: "member", handler: async () => 1 });
mutation("b", { args: { tenantId: v.string() }, access: { role: ["admin"] }, handler: async () => 1 });
query("c", { args: {}, access: { public: "open catalog" }, handler: async () => 1 });
query("d", { args: { tenantId: v.string() }, access: { member: { table: "team", role: ["editor"] } }, handler: async () => 1 });
const shared = "member";
query("e", { args: {}, access: shared, handler: async () => 1 });
query("f", { args: {}, access, handler: async () => 1 });"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn reasoned_marker_does_not_replace_access() {
        let found = lint(
            r#"// vitral:public — open to everyone by design
query("a", { args: { tenantId: v.string() }, handler: async () => 1 });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("missing access"), "{}", found[0]);
    }

    #[test]
    fn rule_of_requireMember_only_counts_with_access_custom() {
        // The engine already checks `member`: the handler does not have to call anything.
        let member = lint(r#"query("a", { args: { tenantId: v.string() }, access: "member", handler: async () => 1 });"#);
        assert!(member.is_empty(), "{member:?}");
        let custom = lint(
            r#"query("a", { args: { tenantId: v.string() }, access: { custom: "the handler owns the guard" }, handler: async () => 1 });"#,
        );
        assert_eq!(custom.len(), 1, "{custom:?}");
        assert!(custom[0].message.contains("requireMember"), "{}", custom[0]);
        let guarded = lint(
            r#"query("a", { args: { tenantId: v.string() }, access: { custom: "the handler owns the guard" },
  handler: async (ctx, args) => { await ctx.auth.requireMember(args.tenantId); } });"#,
        );
        assert!(guarded.is_empty(), "{guarded:?}");
    }

    #[test]
    fn public_action_is_a_finding_and_internal_is_not() {
        let found = lint(
            r#"action("deliverPing", { args: {}, handler: async () => 1 });
internalAction("ok", { args: {}, handler: async () => 1 });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].name.as_str()), ("action", "deliverPing"));
        assert!(found[0].message.contains("internalAction"), "{}", found[0]);
        // A method call named `action` is not a definition.
        assert!(lint("ctx.action(\"x\", {});").is_empty());
    }

    #[test]
    fn httpAction_without_access_is_named_as_route() {
        let found = lint(
            r#"httpAction({ path: "/whatsapp/events", method: "post", handler: async () => ({ status: 200 }) });
httpAction({ pathPrefix: "/hooks/", method: "GET", access: "project", handler: async () => ({ status: 200 }) });
httpAction({ pathPrefix: "/other/", method: "GET", handler: async () => ({ status: 200 }) });
httpAction({ path: "/ok", method: "POST", access: { public: "signed webhook" }, handler: async () => ({ status: 200 }) });"#,
        );
        let names: Vec<_> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["http:POST /whatsapp/events", "http:GET /other/*"], "{found:?}");
        assert!(found.iter().all(|f| f.kind == "httpAction" && f.message.contains("public")), "{found:?}");
    }

    #[test]
    fn spread_or_non_literal_object_is_not_flagged() {
        let found = lint(
            r#"query("a", { ...base, args: {}, handler: async () => 1 });
query("b", def);
query("c", { args: {}, handler: async () => 1, ...extra });"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn file_level_names() {
        let source = r#"const A = 1;
let b = 2, c = 3;
export const D = () => { const inner = 1; };
function f() { function g() {} }
export async function h() {}
function* gen() {}
class K { m() { const z = 1; } }
var old = 1;
const { x } = obj;
const t = `function nope() {}`;
// const commented = 1;
ctx.const = 1;"#;
        let names: Vec<_> = top_level_names(source).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["A", "b", "D", "f", "h", "gen", "K", "old", "t"], "{names:?}");
        assert_eq!(top_level_names(source)[2], ("D".to_string(), 3));
    }

    #[test]
    fn without_tenant_id_in_args_there_is_nothing_to_check() {
        let found = lint(
            r#"query("whoami", { access: { custom: "lint test case" }, args: {}, handler: async (ctx) => ctx.auth.getUserIdentity() });
mutation("addNote", { access: { custom: "lint test case" }, args: { text: v.string() }, handler: async () => 1 });
query("nested", { access: { custom: "lint test case" }, args: { filter: v.object({ tenantId: v.string() }) }, handler: async () => 1 });"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn helper_that_calls_requireMember_counts_even_indirectly() {
        let found = lint(
            r#"async function requireAdmin(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId, { role: "admin" });
}
async function guard(ctx, tenantId) { await requireAdmin(ctx, tenantId); }
query("a", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireAdmin(ctx, a.tenantId); } });
mutation("b", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await guard(ctx, a.tenantId); } });
query("c", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await other(ctx, a.tenantId); } });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "c");
    }

    #[test]
    fn marked_helper_counts_and_one_without_reason_does_not() {
        let marked = lint(
            r#"// vitral:access-helper — tenantId is the caller's tokenIdentifier
async function requireSelf(ctx, tenantId) {
  const me = await ctx.auth.getUserIdentity();
  if (me === null || me.tokenIdentifier !== tenantId) throw new Error("no access");
}
query("mine", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireSelf(ctx, a.tenantId); } });"#,
        );
        assert!(marked.is_empty(), "{marked:?}");
        let bare = lint(
            r#"// vitral:access-helper
async function requireSelf(ctx, tenantId) {}
query("mine", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireSelf(ctx, a.tenantId); } });"#,
        );
        assert_eq!(bare.len(), 2, "{bare:?}");
        assert!(bare.iter().any(|f| f.kind == "access-helper"));
        assert!(bare.iter().any(|f| f.kind == "query" && f.name == "mine"));
    }

    #[test]
    fn requireMember_in_comment_or_string_does_not_count() {
        let found = lint(
            r#"query("a", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    // TODO: await ctx.auth.requireMember(args.tenantId);
    const msg = "ctx.auth.requireMember(x)";
    const t = `${args.tenantId} requireMember(`;
    return msg;
  },
});"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn regex_and_strings_with_parens_do_not_unbalance_search() {
        let found = lint(
            r#"const SAFE = /^[a-z)(]+$/;
const text = "a stray )";
query("a", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => { return SAFE.test(args.tenantId) && "}" ; },
});
query("b", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => { await ctx.auth.requireMember(args.tenantId); },
});"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "a");
    }

    #[test]
    fn method_call_named_query_is_not_a_definition() {
        let found = lint(
            r#"query("a", { access: { custom: "lint test case" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("tasks").where({ tenantId: args.tenantId }).list();
  },
});"#,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn truncated_input_does_not_panic() {
        for source in [
            "function",
            "function*",
            "function *",
            "async function",
            "async function /* x */",
            "function f",
            "function f(",
            "function f()",
            "function f(): Promise<",
            "function f<",
            "function f<T>(",
            "export const x =",
            "query",
            "query(",
            "query(\"a\", {",
            "query(\"a\", { access: { custom: \"lint test case\" }, args",
            "query(\"a\", { access: { custom: \"lint test case\" }, args:",
            "query(\"a\", { access: { custom: \"lint test case\" }, args: v.object(",
            "query(\"a\", { access: { custom: \"lint test case\" }, args: { tenantId",
            "mutation('a",
            "`${",
            "/*",
            "//",
            "\"\\",
            "/[",
        ] {
            let _ = lint(source);
        }
    }

    #[test]
    fn no_scene_prefix_panics() {
        let source = r#"// vitral:access-helper — the tenant is the caller
export async function requireSelf(ctx, t): Promise<{ ok: boolean }> { return { ok: true }; }
/* note */ export const q = query("a", { access: { custom: "lint test case" },
  args: v.object({ "tenantId": v.string() }),
  handler: async (ctx, args) => { await requireSelf(ctx, `${args.tenantId}${`x${1}`}`); return /a[/]b/.test("é"); },
});
mutation('b', { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: (ctx, args) => 1 });
function* gen<T extends { a: 1 }>(x: T): Generator<T> { yield x; }"#;
        for (at, _) in source.char_indices() {
            let _ = lint(&source[..at]);
        }
        assert_eq!(lint(source).len(), 1, "{:?}", lint(source));
    }

    #[test]
    fn deeply_nested_templates_do_not_overflow_stack() {
        for depth in [10, 64, 65, 1_000, 200_000] {
            let open = "`${".repeat(depth);
            let closed = format!("{open}1{}", "}`".repeat(depth));
            let tail = "query(\"a\", { access: { custom: \"lint test case\" }, args: { tenantId: v.string() }, handler: async () => 1 });";
            let _ = lint(&open);
            let _ = lint(&closed);
            let found = lint(&format!("const x = {closed};\n{tail}"));
            // Up to the limit the template closes and the query after it is seen; beyond it, the
            // rest of the file counts as template (it is not checked, but it does not crash either).
            if depth <= MAX_TEMPLATE_NESTING {
                assert_eq!(found.len(), 1, "{depth}: {found:?}");
            }
        }
    }

    #[test]
    fn unreadable_file_does_not_drop_others_findings() {
        let dir = std::env::temp_dir().join(format!("vitral-lint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "query(\"a\", { access: { custom: \"lint test case\" }, args: { tenantId: v.string() }, handler: async () => 1 });").unwrap();
        std::fs::write(dir.join("b.ts"), [0x71u8, 0xff, 0xfe]).unwrap();
        std::fs::write(dir.join("c.d.ts"), [0xffu8]).unwrap();
        let report = check_dir(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(report.findings.len(), 1, "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(report.skipped[0].contains("b.ts"), "{report:?}");
    }

    #[test]
    fn stray_args_before_args_key_does_not_hide_tenant_id() {
        let found = lint(
            r#"query("a", { access: { custom: "lint test case" },
  handler: args => args,
  args: { tenantId: v.string() },
});
query("b", { access: { custom: "lint test case" }, x: cond ? args : { y: 1 }, args: { tenantId: v.string() }, handler: () => 1 });"#,
        );
        assert_eq!(found.len(), 2, "{found:?}");
        // `args: variable` is still not seen.
        assert!(lint(r#"query("c", { access: { custom: "lint test case" }, args: shared, handler: () => 1 });"#).is_empty());
        assert!(lint(r#"query("c", { access: { custom: "lint test case" }, args, handler: () => 1 });"#).is_empty());
    }

    #[test]
    fn recognizes_args_with_v_object() {
        let found = lint(
            r#"query("a", { access: { custom: "lint test case" }, args: v.object({ tenantId: v.string() }), handler: async () => 1 });
mutation("b", { access: { custom: "lint test case" }, args: v . object ( { "tenantId": v.string() } ), handler: async () => 1 });
query("c", { access: { custom: "lint test case" }, args: v.object({ other: v.string() }), handler: async () => 1 });
query("d", { access: { custom: "lint test case" }, args: v.object({ f: v.object({ tenantId: v.string() }) }), handler: async () => 1 });
query("e", { access: { custom: "lint test case" }, args: v.string(), handler: async () => 1 });"#,
        );
        let names: Vec<_> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a", "b"], "{found:?}");
    }

    #[test]
    fn marker_above_counts_for_const_and_export_const() {
        for head in ["const x = ", "export const x = ", "export const x: Foo = ", "let y = ", "export default "] {
            let found = lint(&format!(
                "// vitral:public — open to everyone by design\n{head}query(\"q\", {{ access: {{ custom: \"lint test case\" }}, args: {{ tenantId: v.string() }}, handler: async () => 1 }});"
            ));
            if head == "export default " {
                assert!(!found.is_empty(), "{head}: {found:?}");
            } else {
                assert!(found.is_empty(), "{head}: {found:?}");
            }
        }
        // It does not leak into the neighboring definition.
        let found = lint(
            r#"// vitral:public — the first one is public by design
export const a = query("a", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 1 });
export const b = query("b", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async () => 1 });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "b");
    }

    #[test]
    fn marker_of_helper_counts_with_export_and_async() {
        for head in ["export async function", "export function", "async function"] {
            let found = lint(&format!(
                "// vitral:access-helper — the tenant is the caller\n{head} requireSelf(ctx, t) {{ return 1; }}\nquery(\"m\", {{ access: {{ custom: \"lint test case\" }}, args: {{ tenantId: v.string() }}, handler: async (ctx, a) => {{ await requireSelf(ctx, a.tenantId); }} }});"
            ));
            assert!(found.is_empty(), "{head}: {found:?}");
        }
    }

    #[test]
    fn helper_with_object_return_type_is_recognized() {
        for signature in [
            "async function guard(ctx, t): Promise<{ ok: boolean }>",
            "async function guard(ctx: Ctx, t: string): Promise<Array<{ a: number }> | { b: 1 }>",
            "function guard(ctx, t): { ok: boolean; n: number }",
            "function guard<T extends { a: 1 }>(ctx, t: T): Promise<void>",
            "function guard(ctx, t: { a: string }): (x: number) => { y: 1 }",
            "function guard(ctx, t): Promise<void>",
            "function* guard(ctx, t): Generator<{ a: 1 }>",
        ] {
            let found = lint(&format!(
                "{signature} {{ await ctx.auth.requireMember(t); return {{ ok: true }}; }}\nquery(\"m\", {{ access: {{ custom: \"lint test case\" }}, args: {{ tenantId: v.string() }}, handler: async (ctx, a) => {{ await guard(ctx, a.tenantId); }} }});"
            ));
            assert!(found.is_empty(), "{signature}: {found:?}");
        }
        // An object return type on a function without access does not make it a helper.
        let found = lint(
            r#"async function nope(ctx, t): Promise<{ ok: boolean }> { return { ok: true }; }
query("m", { access: { custom: "lint test case" }, args: { tenantId: v.string() }, handler: async (ctx, a) => { await nope(ctx, a.tenantId); } });"#,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }
}
