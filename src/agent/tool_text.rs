//! Render tool results for the model as plain text.
//!
//! Sending results as JSON strings escapes every newline, tab and quote in
//! file contents and command output, which costs tokens and makes code harder
//! for small models to read. Results keep their structure here: short scalar
//! fields become `key: value` lines and text or list fields follow as raw
//! blocks, with the main text (file content, command output) last.

use serde_json::Value;

/// Fields that carry the result's main text; they are rendered last.
const PRIMARY: &[&str] = &["content", "output", "results", "diff", "report", "files"];

/// A scalar shorter than this, without newlines, stays on its key's line.
const INLINE_LIMIT: usize = 200;

pub(crate) fn render(output: &Value) -> String {
    let Some(fields) = output.as_object() else {
        return match output {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
    };
    // Nested structure (helper lists, plans) reads better as JSON.
    let nested = fields.values().any(|value| match value {
        Value::Object(_) => true,
        Value::Array(items) => !items.iter().all(Value::is_string),
        _ => false,
    });
    if nested {
        return output.to_string();
    }
    let mut lines = Vec::new();
    let mut blocks = Vec::new();
    for (key, value) in fields {
        match value {
            Value::String(text) if text.contains('\n') || text.len() > INLINE_LIMIT => {
                blocks.push((key, text.clone()));
            }
            Value::String(text) => lines.push(format!("{key}: {text}")),
            Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_string) => {
                let list = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| format!("- {item}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                blocks.push((key, list));
            }
            other => lines.push(format!("{key}: {other}")),
        }
    }
    blocks.sort_by_key(|(key, _)| PRIMARY.contains(&key.as_str()));
    for (key, text) in blocks {
        lines.push(format!("{key}:\n{text}"));
    }
    lines.join("\n")
}

/// Best-effort inverse of [`render`] for tests that inspect what the model saw.
#[cfg(test)]
pub(crate) fn parse(text: &str) -> Value {
    let mut fields = serde_json::Map::new();
    let mut block: Option<(String, Vec<&str>)> = None;
    let key_line = |line: &str| -> Option<(String, Option<String>)> {
        let (key, rest) = line.split_once(':')?;
        (!key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .then(|| (key.to_owned(), rest.strip_prefix(' ').map(str::to_owned)))
    };
    let finish = |fields: &mut serde_json::Map<String, Value>, (key, body): (String, Vec<&str>)| {
        let value = if !body.is_empty() && body.iter().all(|line| line.starts_with("- ")) {
            Value::Array(
                body.iter()
                    .map(|line| Value::String(line[2..].to_owned()))
                    .collect(),
            )
        } else {
            Value::String(body.join("\n"))
        };
        fields.insert(key, value);
    };
    for line in text.lines() {
        match key_line(line) {
            Some((key, Some(value))) if block.is_none() => {
                let parsed =
                    serde_json::from_str(&value).unwrap_or_else(|_| Value::String(value.clone()));
                fields.insert(key, parsed);
            }
            Some((key, None)) if line.ends_with(':') => {
                if let Some(done) = block.take() {
                    finish(&mut fields, done);
                }
                block = Some((key, Vec::new()));
            }
            _ => match &mut block {
                Some((_, body)) => body.push(line),
                None => {
                    return Value::String(text.to_owned());
                }
            },
        }
    }
    if let Some(done) = block.take() {
        finish(&mut fields, done);
    }
    Value::Object(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_content_is_sent_raw_after_its_metadata() {
        let text = render(&json!({
            "path": "src/a.rs",
            "lines": "1-2 of 2",
            "content": "     1\tfn main() {\n     2\t    println!(\"hi\");",
        }));
        assert_eq!(
            text,
            "lines: 1-2 of 2\npath: src/a.rs\ncontent:\n     1\tfn main() {\n     2\t    println!(\"hi\");"
        );
        assert!(!text.contains("\\n") && !text.contains("\\\""));
    }

    #[test]
    fn command_results_keep_exit_code_and_output() {
        let text = render(&json!({"exit_code": 1, "timed_out": false, "output": "FAIL x\nok y\n"}));
        assert_eq!(
            text,
            "exit_code: 1\ntimed_out: false\noutput:\nFAIL x\nok y\n"
        );
        let parsed = parse(&text);
        assert_eq!(parsed["exit_code"], 1);
        assert_eq!(parsed["timed_out"], false);
    }

    #[test]
    fn errors_lists_and_nested_values_stay_readable() {
        assert_eq!(
            render(&json!({"error": "no such file"})),
            "error: no such file"
        );
        let text = render(&json!({"files": ["a.rs", "b/c.rs"], "truncated": false}));
        assert_eq!(text, "truncated: false\nfiles:\n- a.rs\n- b/c.rs");
        assert_eq!(parse(&text)["files"], json!(["a.rs", "b/c.rs"]));
        assert_eq!(
            render(&json!({"edited": true, "path": "x"})),
            "edited: true\npath: x"
        );
        assert_eq!(render(&json!({"n": {"a": 1}})), "{\"n\":{\"a\":1}}");
        assert_eq!(render(&json!("plain")), "plain");
    }
}
