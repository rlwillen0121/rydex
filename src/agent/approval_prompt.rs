use serde_json::Value;
use std::path::{Path, PathBuf};

/// A description of the exact action awaiting the interactive user's decision.
#[derive(Clone, Debug)]
pub struct ApprovalPrompt {
    pub title: &'static str,
    pub detail: String,
    pub workspace: PathBuf,
    pub session_grant_available: bool,
    pub project_grant_available: bool,
}

impl ApprovalPrompt {
    pub(super) fn new(
        tool: &str,
        arguments_json: &str,
        check: &[String],
        workspace: &Path,
    ) -> Self {
        let title = match tool {
            "run_check" => "Allow this command?",
            "bash" => "Run this shell command?",
            "edit_file" => "Allow this file edit?",
            "write_file" => "Allow this file to be created?",
            "read_file" => "Allow this file to be read?",
            "list_dir" => "Allow this directory to be listed?",
            "delegate" => "Start these helpers?",
            _ => "Allow this tool call?",
        };
        let parsed = serde_json::from_str::<Value>(arguments_json)
            .unwrap_or_else(|_| Value::String(arguments_json.to_owned()));
        let detail = match tool {
            "run_check" => display_command(check),
            "read_file" | "list_dir" => parsed["path"]
                .as_str()
                .map(display_argument)
                .unwrap_or_else(|| format!("Arguments: {}", display_json_value(&parsed))),
            "delegate" => delegate_detail(&parsed),
            "bash" => shell_detail(&parsed),
            "edit_file" | "write_file" => {
                let target = parsed["path"]
                    .as_str()
                    .map(display_argument)
                    .unwrap_or_else(|| "<missing path>".to_owned());
                let mut change = parsed.clone();
                if let Some(object) = change.as_object_mut() {
                    object.remove("path");
                }
                redact_sensitive_values(&mut change);
                let heading = if tool == "write_file" {
                    "Proposed content:"
                } else {
                    "Proposed change:"
                };
                format!(
                    "Target: {target}\n{heading}\n{}",
                    change_lines(tool, &change)
                )
            }
            _ => format!(
                "Tool: {}\nArguments: {}",
                display_argument(tool),
                display_json_value(&parsed)
            ),
        };
        Self {
            title,
            detail,
            workspace: workspace.to_owned(),
            session_grant_available: false,
            project_grant_available: false,
        }
    }

    /// Show a `write_file` call that replaces an existing file as a line
    /// diff of the file's current contents against the proposed ones.
    pub(super) fn replacing(mut self, arguments_json: &str, original: &str) -> Self {
        let parsed = serde_json::from_str::<Value>(arguments_json).unwrap_or(Value::Null);
        let (Some(path), Some(content)) = (parsed["path"].as_str(), parsed["content"].as_str())
        else {
            return self;
        };
        let mut change = serde_json::json!({"old":original,"new":content});
        redact_sensitive_values(&mut change);
        let mut lines = Vec::new();
        append_replacement(&mut lines, &change);
        if lines.is_empty() {
            lines.push("  (no change)".to_owned());
        }
        self.title = "Allow this file to be replaced?";
        self.detail = format!(
            "Target: {}\nProposed change:\n{}",
            display_argument(path),
            lines.join("\n")
        );
        self
    }

    pub(super) fn with_grant_availability(
        mut self,
        session_grant_available: bool,
        project_grant_available: bool,
    ) -> Self {
        self.session_grant_available = session_grant_available;
        self.project_grant_available = project_grant_available;
        self
    }

    pub fn offers(&self, choice: crate::decisions::ApprovalChoice) -> bool {
        use crate::decisions::ApprovalChoice;
        match choice {
            ApprovalChoice::Once | ApprovalChoice::Deny => true,
            ApprovalChoice::Session => self.session_grant_available,
            ApprovalChoice::Project => self.project_grant_available,
        }
    }

    pub fn directory(&self) -> String {
        display_argument(&self.workspace.to_string_lossy())
    }
}

/// Compact JSON keeps the prompt as one wrapped line so the approval panel can
/// scroll it without losing the argument boundaries. Known credential fields
/// are redacted before display; invisible code points are written as JSON
/// escapes so they cannot reorder or conceal the displayed arguments.
fn display_json_value(value: &Value) -> String {
    let mut safe = value.clone();
    redact_sensitive_values(&mut safe);
    let serialized =
        serde_json::to_string(&safe).unwrap_or_else(|_| "\"[arguments unavailable]\"".to_owned());
    escape_json_invisibles(&serialized)
}

fn change_lines(tool: &str, change: &Value) -> String {
    let mut lines = Vec::new();
    if tool == "write_file" {
        if let Some(content) = change["content"].as_str() {
            append_prefixed_lines(&mut lines, "+", content);
        } else {
            lines.push(format!("  + {}", display_json_value(change)));
        }
    } else if let Some(edits) = change["edits"].as_array() {
        for (index, edit) in edits.iter().enumerate() {
            if edits.len() > 1 {
                lines.push(format!("  Edit {} of {}:", index + 1, edits.len()));
            }
            append_replacement(&mut lines, edit);
        }
    } else {
        append_replacement(&mut lines, change);
    }
    if lines.is_empty() {
        lines.push(format!("  + {}", display_json_value(change)));
    }
    lines.join("\n")
}

/// One `old` → `new` replacement as a line diff: unchanged lines are context,
/// so a one-line change inside a copied block shows as one `-` and one `+`.
fn append_replacement(output: &mut Vec<String>, edit: &Value) {
    match (edit["old"].as_str(), edit["new"].as_str()) {
        (Some(old), Some(new)) => {
            for line in crate::tools::replacement_diff_lines(old, new) {
                let mut characters = line.chars();
                let marker = characters.next().unwrap_or(' ');
                let text = characters.as_str();
                output.push(match marker {
                    '-' | '+' => format!("  {marker} {text}"),
                    ' ' => format!("    {text}"),
                    _ => format!("  {line}"),
                });
            }
        }
        (old, new) => {
            if let Some(old) = old {
                append_prefixed_lines(output, "-", old);
            }
            if let Some(new) = new {
                append_prefixed_lines(output, "+", new);
            }
        }
    }
}

fn append_prefixed_lines(output: &mut Vec<String>, sign: &str, text: &str) {
    for line in text.split('\n') {
        output.push(format!("  {sign} {}", escape_diff_line(line)));
    }
}

fn escape_diff_line(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for ch in text.chars() {
        if is_invisible(ch) {
            safe.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            safe.push(ch);
        }
    }
    safe
}

fn redact_sensitive_values(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                if sensitive_key(key) {
                    *value = Value::String("[REDACTED]".to_owned());
                } else {
                    redact_sensitive_values(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_sensitive_values(value);
            }
        }
        Value::String(text) => *text = redact_inline_credentials(text),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn redact_inline_credentials(text: &str) -> String {
    // File contents are often themselves JSON. Redact named fields inside that
    // content too, but do not recursively reinterpret nested string values.
    if let Ok(mut value) = serde_json::from_str::<Value>(text) {
        redact_embedded_json(&mut value);
        if let Ok(encoded) = serde_json::to_string(&value) {
            return encoded;
        }
    }

    text.split_inclusive('\n')
        .map(redact_credential_line)
        .collect()
}

fn redact_embedded_json(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                if sensitive_key(key) {
                    *value = Value::String("[REDACTED]".to_owned());
                } else {
                    redact_embedded_json(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_embedded_json(value);
            }
        }
        Value::String(text) => *text = redact_credential_lines_only(text),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn redact_credential_lines_only(text: &str) -> String {
    text.split_inclusive('\n')
        .map(redact_credential_line)
        .collect()
}

fn redact_credential_line(line: &str) -> String {
    let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    };
    let lower = body.to_ascii_lowercase();
    if let Some(start) = lower.find("bearer ") {
        let end = start + "bearer ".len();
        return format!("{}[REDACTED]{ending}", &body[..end]);
    }

    let delimiter = body.char_indices().find(|(_, ch)| matches!(ch, '=' | ':'));
    if let Some((index, _ch)) = delimiter {
        let key = body[..index]
            .trim()
            .trim_start_matches(['-', '$', '{', '[', '"', '\'', ' '])
            .trim_end_matches(['"', '\'', ' ']);
        if sensitive_key(key) {
            return format!("{}[REDACTED]{ending}", &body[..=index]);
        }
    }
    line.to_owned()
}

fn sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    matches!(
        normalized.as_str(),
        "key" | "auth" | "cookie" | "otp" | "seed"
    ) || [
        "password",
        "passwd",
        "passphrase",
        "token",
        "secret",
        "credential",
        "authorization",
        "apikey",
        "accesskey",
        "privatekey",
        "signingkey",
        "cookie",
        "mfa",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn display_command(arguments: &[String]) -> String {
    let mut redact_next = false;
    let mut displayed = Vec::with_capacity(arguments.len());
    for argument in arguments {
        if redact_next {
            displayed.push("'[REDACTED]'".to_owned());
            redact_next = false;
            continue;
        }
        if let Some((name, _value)) = argument.split_once('=')
            && sensitive_key(name.trim_start_matches('-'))
        {
            displayed.push(format!("{}=[REDACTED]", display_argument(name)));
            continue;
        }
        if argument.starts_with('-') && sensitive_key(argument.trim_start_matches('-')) {
            displayed.push(display_argument(argument));
            redact_next = true;
            continue;
        }
        displayed.push(display_argument(&redact_credential_line(argument)));
    }
    displayed.join(" ")
}

/// The exact command, line by line, with invisible characters escaped so
/// nothing it does is hidden from the person approving it, then the model's
/// stated purpose and any time limit.
fn shell_detail(parsed: &Value) -> String {
    let Some(command) = parsed["command"].as_str() else {
        return format!("Arguments: {}", display_json_value(parsed));
    };
    let mut lines = Vec::new();
    for (index, line) in command.split('\n').enumerate() {
        let prefix = if index == 0 { "$ " } else { "  " };
        lines.push(format!("{prefix}{}", escape_diff_line(line)));
    }
    if let Some(description) = parsed["description"]
        .as_str()
        .filter(|description| !description.trim().is_empty())
    {
        lines.push(format!(
            "Purpose: {}",
            display_text(&one_line(description, 200))
        ));
    }
    if let Some(seconds) = parsed["timeout_seconds"].as_u64() {
        lines.push(format!("Time limit: {seconds} s"));
    }
    lines.join("\n")
}

/// Keep argument boundaries visible and escape controls/format characters that
/// can redraw, reorder, or hide terminal output.
/// One line per built-in helper: its kind, scope and the start of its brief.
fn delegate_detail(parsed: &Value) -> String {
    let Some(tasks) = parsed["tasks"].as_array() else {
        return format!("Arguments: {}", display_json_value(parsed));
    };
    let mut lines = Vec::with_capacity(tasks.len() + 1);
    if let Some(reason) = parsed["reason"].as_str() {
        lines.push(format!("Reason: {}", display_text(&one_line(reason, 200))));
    }
    for task in tasks {
        let kind = task["kind"].as_str().unwrap_or("?");
        let brief = task["brief"].as_str().unwrap_or_default();
        let scope = task["scope"]
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|scope| !scope.is_empty())
            .map(|scope| format!(" [{}]", display_text(&one_line(&scope, 120))))
            .unwrap_or_default();
        lines.push(format!(
            "{}{scope}: {}",
            display_text(kind),
            display_text(&one_line(brief, 200))
        ));
    }
    lines.join("\n")
}

/// Prose shown as-is unless it hides control or bidirectional characters.
fn display_text(value: &str) -> String {
    if value.chars().any(is_invisible) {
        display_argument(value)
    } else {
        value.to_owned()
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = line.chars();
    let kept = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

fn display_argument(value: &str) -> String {
    if value.chars().any(is_invisible) {
        let mut quoted = String::from("$'");
        for ch in value.chars() {
            match ch {
                '\n' => quoted.push_str("\\n"),
                '\r' => quoted.push_str("\\r"),
                '\t' => quoted.push_str("\\t"),
                '\'' | '\\' => {
                    quoted.push('\\');
                    quoted.push(ch);
                }
                ch if is_invisible(ch) => quoted.push_str(&format!("\\u{{{:x}}}", ch as u32)),
                ch => quoted.push(ch),
            }
        }
        quoted.push('\'');
        return quoted;
    }
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@%+=,".contains(&b))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn is_invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch as u32,
            0x00ad
                | 0x034f
                | 0x061c
                | 0x115f..=0x1160
                | 0x17b4..=0x17b5
                | 0x180b..=0x180f
                | 0x200b..=0x200f
                | 0x2028..=0x202e
                | 0x2060..=0x206f
                | 0x3164
                | 0xfe00..=0xfe0f
                | 0xfeff
                | 0xffa0
                | 0xfff0..=0xfff8
                | 0x1bca0..=0x1bca3
                | 0x1d173..=0x1d17a
                | 0xe0000..=0xe0fff
        )
}

fn escape_json_invisibles(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for ch in text.chars() {
        if !is_invisible(ch) {
            safe.push(ch);
            continue;
        }
        let mut units = [0; 2];
        for unit in ch.encode_utf16(&mut units).iter() {
            safe.push_str(&format!("\\u{unit:04x}"));
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_check_shows_argv_and_actual_directory() {
        let args = ["cargo", "test", "--", "one case", "", "it's", "$(example)"].map(String::from);
        let prompt = ApprovalPrompt::new("run_check", "{}", &args, Path::new("/work/pitboard"));
        assert_eq!(prompt.title, "Allow this command?");
        assert_eq!(
            prompt.detail,
            "cargo test -- 'one case' '' 'it'\\''s' '$(example)'"
        );
        assert_eq!(prompt.directory(), "/work/pitboard");
    }

    #[test]
    fn persistent_choices_are_offered_only_when_enabled_for_the_action() {
        use crate::decisions::ApprovalChoice;

        let once_only = ApprovalPrompt::new("list_dir", r#"{"path":"."}"#, &[], Path::new("/repo"));
        assert!(once_only.offers(ApprovalChoice::Once));
        assert!(once_only.offers(ApprovalChoice::Deny));
        assert!(!once_only.offers(ApprovalChoice::Session));
        assert!(!once_only.offers(ApprovalChoice::Project));

        let persistent = once_only.with_grant_availability(true, false);
        assert!(persistent.offers(ApprovalChoice::Session));
        assert!(!persistent.offers(ApprovalChoice::Project));
    }

    #[test]
    fn edits_and_writes_show_target_and_proposed_change_with_terminal_escapes() {
        let prompt = ApprovalPrompt::new(
            "edit_file",
            r#"{"path":"src/a\n\u202e.rs","edits":[{"old":"safe","new":"Authorization: Bearer hidden-token\nAPI_KEY=hidden-key\nfinish"}]}"#,
            &[],
            Path::new("/repo"),
        );
        assert!(prompt.detail.contains("Target: $'src/a\\n\\u{202e}.rs'"));
        assert!(prompt.detail.contains("\nProposed change:\n  - safe"));
        assert!(
            prompt.detail.contains(
                "  + Authorization: Bearer [REDACTED]\n  + API_KEY=[REDACTED]\n  + finish"
            )
        );
        assert!(!prompt.detail.contains("hidden-token"));
        assert!(!prompt.detail.contains("hidden-key"));

        let write = ApprovalPrompt::new(
            "write_file",
            r#"{"path":".env.local","content":"API_KEY=do-not-show"}"#,
            &[],
            Path::new("/repo"),
        );
        assert!(write.detail.contains("Target: .env.local"));
        assert!(
            write
                .detail
                .contains("\nProposed content:\n  + API_KEY=[REDACTED]")
        );
        assert!(!write.detail.contains("do-not-show"));
    }

    #[test]
    fn edit_cards_show_a_line_diff_with_unchanged_lines_as_context() {
        let prompt = ApprovalPrompt::new(
            "edit_file",
            r#"{"path":"src/lib.rs","edits":[{"old":"struct Display {\n    width: u16,\n    height: u16,\n}","new":"struct Display {\n    width: u32,\n    height: u16,\n}"}]}"#,
            &[],
            Path::new("/repo"),
        );
        assert_eq!(
            prompt.detail,
            "Target: src/lib.rs\nProposed change:\n    struct Display {\n  -     width: u16,\n  +     width: u32,\n        height: u16,\n    }"
        );

        let several = ApprovalPrompt::new(
            "edit_file",
            r#"{"path":"a.txt","edits":[{"old":"one","new":"uno"},{"old":"two\nthree","new":"two\n3"}]}"#,
            &[],
            Path::new("/repo"),
        );
        assert!(several.detail.contains(
            "  Edit 1 of 2:\n  - one\n  + uno\n  Edit 2 of 2:\n    two\n  - three\n  + 3"
        ));

        // The single-replacement form and a pure insertion.
        let insertion = ApprovalPrompt::new(
            "edit_file",
            r#"{"path":"a.txt","old":"fn a() {}\n","new":"fn a() {}\nfn b() {}\n"}"#,
            &[],
            Path::new("/repo"),
        );
        assert!(
            insertion
                .detail
                .ends_with("Proposed change:\n    fn a() {}\n  + fn b() {}"),
            "{}",
            insertion.detail
        );
    }

    #[test]
    fn replacing_writes_show_a_diff_against_the_current_file() {
        let arguments = r#"{"path":"src/lib.rs","content":"fn a() {}\nfn b() -> u32 { 2 }\nTOKEN=new-secret\n"}"#;
        let prompt = ApprovalPrompt::new("write_file", arguments, &[], Path::new("/repo"))
            .replacing(arguments, "fn a() {}\nfn b() -> u32 { 1 }\n");
        assert_eq!(prompt.title, "Allow this file to be replaced?");
        assert_eq!(
            prompt.detail,
            "Target: src/lib.rs\nProposed change:\n    fn a() {}\n  - fn b() -> u32 { 1 }\n  + fn b() -> u32 { 2 }\n  + TOKEN=[REDACTED]"
        );

        let create = ApprovalPrompt::new("write_file", arguments, &[], Path::new("/repo"));
        assert_eq!(create.title, "Allow this file to be created?");
        assert!(create.detail.contains("\nProposed content:\n  + fn a() {}"));
    }

    #[test]
    fn unknown_calls_show_complete_json_but_redact_credentials() {
        let prompt = ApprovalPrompt::new(
            "mcp__example__send",
            r#"{"url":"https://example.test","headers":{"Authorization":"Bearer secret-value"},"payload":{"note":"go\u001b[2J\u202e","api_key":"api-secret"}}"#,
            &[],
            Path::new("/repo"),
        );
        assert_eq!(prompt.title, "Allow this tool call?");
        assert!(
            prompt
                .detail
                .contains("Tool: mcp__example__send\nArguments: {")
        );
        assert!(prompt.detail.contains("https://example.test"));
        assert!(prompt.detail.contains("\\u001b[2J"));
        assert!(prompt.detail.contains("\\u202e"));
        assert!(prompt.detail.contains("[REDACTED]"));
        assert!(!prompt.detail.contains("secret-value"));
        assert!(!prompt.detail.contains("api-secret"));
    }

    #[test]
    fn check_arguments_with_secret_flags_do_not_show_the_secret_value() {
        let args = [
            "cargo",
            "test",
            "--token",
            "very-secret",
            "--api-key=hidden",
        ]
        .map(String::from);
        let prompt = ApprovalPrompt::new("run_check", "{}", &args, Path::new("/repo"));
        assert!(prompt.detail.contains("--token '[REDACTED]'"));
        assert!(prompt.detail.contains("--api-key=[REDACTED]"));
        assert!(!prompt.detail.contains("very-secret"));
        assert!(!prompt.detail.contains("hidden"));
    }
}
