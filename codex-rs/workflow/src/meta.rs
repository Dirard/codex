//! Static validation of a workflow script before a run is created (UC1, R1.2, R1.3), and the
//! dialect its `meta.phases` select (`specs/claude-workflows-on-codex-2026-12-21.md`, UC1).

use std::fmt;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::args::ArgsSchema;
use crate::args::check_args_schema;
use crate::literal::object_key_order;
use crate::literal::parse_literal;
use crate::scan::Token;
use crate::scan::TokenKind;
use crate::scan::scan;

/// Largest accepted script, in bytes.
pub const MAX_SCRIPT_BYTES: usize = 256 * 1024;
/// Largest accepted `args`, in bytes of compact JSON.
pub const MAX_ARGS_BYTES: usize = 1024 * 1024;
/// Most phases a script may declare in `meta.phases`.
pub const MAX_PHASES: usize = 32;
/// Longest `meta.name`, in characters.
const MAX_NAME_CHARS: usize = 64;
/// Name of a script whose `meta.name` has no usable character.
const FALLBACK_NAME: &str = "workflow";
/// Longest phase title, in characters.
pub const MAX_PHASE_TITLE_CHARS: usize = 120;
/// Longest `meta.description`, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 2000;

/// The `export const meta` object of a workflow script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowMeta {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub phases: Vec<String>,
    /// `meta.args`: the JSON Schema `args` are checked against before a run is created
    /// (builtin-workflows UC3, R3.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<ArgsSchema>,
}

/// A script that passed static validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedScript {
    pub meta: WorkflowMeta,
    /// The script with its `export` keyword blanked, so line and column numbers of the
    /// original script stay valid inside the generated cell.
    pub body: String,
    /// `meta.phases` is a non-empty array of strings only, so the script gets the globals of
    /// the fork's first dialect; any other script gets those of Claude Code (dialects UC1,
    /// R1.1).
    pub legacy: bool,
    /// `meta.name` as written, when it is not a valid name and [`WorkflowMeta::name`] differs
    /// from it (dialects R1.4).
    pub source_name: Option<String>,
}

/// The validation rule a script violated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptRule {
    Size,
    ArgsSize,
    Syntax,
    Meta,
    Export,
    Import,
    Determinism,
}

impl ScriptRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::ArgsSize => "args_size",
            Self::Syntax => "syntax",
            Self::Meta => "meta",
            Self::Export => "export",
            Self::Import => "import",
            Self::Determinism => "determinism",
        }
    }
}

/// A static validation failure with the violated rule and the script line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptError {
    pub rule: ScriptRule,
    pub line: Option<usize>,
    pub message: String,
}

impl ScriptError {
    fn new(rule: ScriptRule, line: Option<usize>, message: impl Into<String>) -> Self {
        Self {
            rule,
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(
                formatter,
                "workflow script rejected (rule `{}`, line {line}): {}",
                self.rule.as_str(),
                self.message
            ),
            None => write!(
                formatter,
                "workflow script rejected (rule `{}`): {}",
                self.rule.as_str(),
                self.message
            ),
        }
    }
}

impl std::error::Error for ScriptError {}

/// Checks the serialized size of `args` (R1.3).
pub fn check_args_size(args_json: &str) -> Result<(), ScriptError> {
    if args_json.len() > MAX_ARGS_BYTES {
        return Err(ScriptError::new(
            ScriptRule::ArgsSize,
            None,
            format!(
                "args take {} bytes after serialization; the limit is {MAX_ARGS_BYTES}",
                args_json.len()
            ),
        ));
    }
    Ok(())
}

/// UC1: validate a script statically and extract its `meta` without running it.
///
/// The script must start, after optional comments, with
/// `export const meta = <object literal>;`. Any other `export`, any `import`, and calls of
/// `Date.now`, `Math.random`, `performance.now`, `Date()` or `new Date()` without
/// arguments in code (not in strings or comments) are rejected with their line.
pub fn parse_script(source: &str) -> Result<ParsedScript, ScriptError> {
    if source.len() > MAX_SCRIPT_BYTES {
        return Err(ScriptError::new(
            ScriptRule::Size,
            None,
            format!(
                "the script has {} bytes; the limit is {MAX_SCRIPT_BYTES}",
                source.len()
            ),
        ));
    }
    let tokens = scan(source)
        .map_err(|error| ScriptError::new(ScriptRule::Syntax, Some(error.line), error.message))?;
    let (extracted, export_token) = extract_meta(source, &tokens)?;
    check_tokens(&tokens)?;
    let mut body = String::with_capacity(source.len());
    body.push_str(&source[..export_token.start]);
    body.push_str(&" ".repeat(export_token.text.len()));
    body.push_str(&source[export_token.end()..]);
    let ExtractedMeta {
        meta,
        legacy,
        source_name,
    } = extracted;
    Ok(ParsedScript {
        meta,
        body,
        legacy,
        source_name,
    })
}

const META_PREFIX: &str =
    "the script must start with `export const meta = { name, description, phases };`";

/// The validated `meta` and what its literal says about the script.
struct ExtractedMeta {
    meta: WorkflowMeta,
    legacy: bool,
    source_name: Option<String>,
}

fn extract_meta<'a>(
    source: &'a str,
    tokens: &[Token<'a>],
) -> Result<(ExtractedMeta, Token<'a>), ScriptError> {
    let line = tokens.first().map(|token| token.line);
    let meta_error = |line: Option<usize>, message: &str| {
        ScriptError::new(ScriptRule::Meta, line, format!("{message}; {META_PREFIX}"))
    };
    let [export, keyword, name, equals, open, ..] = tokens else {
        return Err(meta_error(line, "missing meta export"));
    };
    if !export.is_ident("export")
        || !keyword.is_ident("const")
        || !name.is_ident("meta")
        || !equals.is_punct("=")
        || !open.is_punct("{")
    {
        return Err(meta_error(line, "missing meta export"));
    }
    let mut depth = 0usize;
    let mut close = None;
    for token in &tokens[4..] {
        if token.kind != TokenKind::Punct {
            continue;
        }
        match token.text {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    close = Some(*token);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return Err(meta_error(Some(open.line), "unterminated meta object"));
    };
    let literal = &source[open.start..close.end()];
    let value = parse_literal(literal).map_err(|error| {
        let line = open.line + literal[..error.offset].matches('\n').count();
        ScriptError::new(
            ScriptRule::Meta,
            Some(line),
            format!("meta must be a plain object literal: {}", error.message),
        )
    })?;
    let mut extracted = validate_meta(value, open.line)?;
    if let Some(args) = &mut extracted.meta.args {
        args.order = object_key_order(literal, &["args", "properties"]);
    }
    Ok((extracted, *export))
}

fn validate_meta(value: Value, line: usize) -> Result<ExtractedMeta, ScriptError> {
    let error = |message: String| ScriptError::new(ScriptRule::Meta, Some(line), message);
    let Value::Object(object) = value else {
        return Err(error("meta must be an object".to_string()));
    };
    let source_name = match object.get("name") {
        Some(Value::String(name)) if !name.is_empty() => name,
        _ => return Err(error("meta.name must be a non-empty string".to_string())),
    };
    let name = run_name(source_name);
    let description = match object.get("description") {
        Some(Value::String(description)) if !description.trim().is_empty() => description.clone(),
        _ => {
            return Err(error(
                "meta.description must be a non-empty string".to_string(),
            ));
        }
    };
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(error(format!(
            "meta.description is longer than {MAX_DESCRIPTION_CHARS} characters"
        )));
    }
    let phases = match object.get("phases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_PHASES {
                return Err(error(format!(
                    "meta.phases has {} entries; the limit is {MAX_PHASES}",
                    items.len()
                )));
            }
            let mut phases = Vec::with_capacity(items.len());
            for item in items {
                // `detail` and `model` of a phase object are not shown anywhere.
                let title = match item {
                    Value::Object(phase) => phase.get("title").and_then(Value::as_str),
                    phase => phase.as_str(),
                };
                match title {
                    Some(title)
                        if !title.trim().is_empty()
                            && title.chars().count() <= MAX_PHASE_TITLE_CHARS =>
                    {
                        phases.push(title.to_string());
                    }
                    _ => {
                        return Err(error(format!(
                            "meta.phases must contain `{{ title }}` objects or strings, with non-empty titles of at most {MAX_PHASE_TITLE_CHARS} characters"
                        )));
                    }
                }
            }
            phases
        }
        Some(_) => {
            return Err(error(
                "meta.phases must be an array of `{ title }` objects or strings".to_string(),
            ));
        }
    };
    let legacy = matches!(
        object.get("phases"),
        Some(Value::Array(items)) if !items.is_empty() && items.iter().all(Value::is_string)
    );
    // Builtin-workflows R3.1: `meta.args` is an object schema of the workflow subset.
    let args = match object.get("args") {
        None | Some(Value::Null) => None,
        Some(schema) => {
            check_args_schema(schema).map_err(|message| error(format!("meta.args: {message}")))?;
            Some(ArgsSchema::from(schema.clone()))
        }
    };
    Ok(ExtractedMeta {
        legacy,
        source_name: (name != *source_name).then(|| source_name.clone()),
        meta: WorkflowMeta {
            name,
            description,
            phases,
            args,
        },
    })
}

/// Dialects R1.4: the run name of `meta.name`: `-` for each character a name must not have,
/// from the first letter or digit on, within the length limit. The result is a valid name.
fn run_name(source_name: &str) -> String {
    let name: String = source_name
        .chars()
        .map(|ch| if is_name_char(ch) { ch } else { '-' })
        .skip_while(|ch| !ch.is_ascii_alphanumeric())
        .take(MAX_NAME_CHARS)
        .collect();
    if name.is_empty() {
        FALLBACK_NAME.to_string()
    } else {
        name
    }
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Whether `name` matches `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric() && name.len() <= MAX_NAME_CHARS && chars.all(is_name_char)
}

fn check_tokens(tokens: &[Token<'_>]) -> Result<(), ScriptError> {
    let code: Vec<&Token<'_>> = tokens.iter().collect();
    for (index, token) in code.iter().enumerate() {
        if token.kind != TokenKind::Ident {
            continue;
        }
        let previous = index.checked_sub(1).map(|index| code[index]);
        if previous.is_some_and(Token::is_member_access) {
            continue;
        }
        let next = code.get(index + 1).copied();
        let after_next = code.get(index + 2).copied();
        match token.text {
            "export" if index > 0 => {
                return Err(ScriptError::new(
                    ScriptRule::Export,
                    Some(token.line),
                    "only `export const meta` is allowed; remove other exports",
                ));
            }
            "import" => {
                return Err(ScriptError::new(
                    ScriptRule::Import,
                    Some(token.line),
                    "imports are not available in workflow scripts",
                ));
            }
            "Date" | "Math" | "performance" => {
                let member = match (next, after_next) {
                    (Some(access), Some(member))
                        if access.is_member_access() && member.kind == TokenKind::Ident =>
                    {
                        Some(member.text)
                    }
                    _ => None,
                };
                let forbidden = match (token.text, member) {
                    ("Date", Some("now")) => Some("Date.now()"),
                    ("Math", Some("random")) => Some("Math.random()"),
                    ("performance", Some("now")) => Some("performance.now()"),
                    ("Date", None) => {
                        date_constructor_without_arguments(previous, next, after_next)
                    }
                    _ => None,
                };
                if let Some(forbidden) = forbidden {
                    return Err(ScriptError::new(
                        ScriptRule::Determinism,
                        Some(token.line),
                        format!(
                            "{forbidden} is not allowed: workflow scripts must be deterministic; pass times or random values in args"
                        ),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `new Date()`, `new Date` and `Date()` read the current time; `new Date(x)` does not.
fn date_constructor_without_arguments(
    previous: Option<&Token<'_>>,
    next: Option<&Token<'_>>,
    after_next: Option<&Token<'_>>,
) -> Option<&'static str> {
    let constructed = previous.is_some_and(|previous| previous.is_ident("new"));
    let called = next.is_some_and(|next| next.is_punct("("));
    let empty_call = called && after_next.is_some_and(|after| after.is_punct(")"));
    match (constructed, called) {
        (true, true) if empty_call => Some("new Date()"),
        (true, false) => Some("new Date"),
        (false, true) => Some("Date()"),
        _ => None,
    }
}

#[cfg(test)]
#[path = "meta_tests.rs"]
mod tests;
