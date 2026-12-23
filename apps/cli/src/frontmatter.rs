//! Restricted Markdown metadata shared by skills and custom agents.
use ronin_agent_core::detect_secret;
use serde_json::{Map, Value};
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

fn scalar(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.starts_with('"') {
        return serde_json::from_str(value).map_err(|_| "invalid double-quoted string".into());
    }
    if value.starts_with('\'') {
        if let Some(inner) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            if !inner.replace("''", "").contains('\'') {
                return Ok(inner.replace("''", "'"));
            }
        }
        return Err("invalid single-quoted string".into());
    }
    if value.is_empty()
        || value.starts_with(['[', '{', '|', '>', '&', '!', '#', ']', '}'])
        || value.starts_with("- ")
        || value.contains(": ")
    {
        return Err("expected a simple scalar or quoted string".into());
    }
    Ok(value.to_owned())
}

fn inline_list(raw: &str) -> Result<Vec<String>, String> {
    let Some(items) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err("unterminated list".into());
    };
    let mut values = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in items.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else if delimiter == '"' && ch == '\\' {
                escaped = true;
            }
        } else if ch == ',' {
            match scalar(&items[start..index]) {
                Ok(value) => values.push(value),
                Err(e) => return Err(e),
            }
            start = index + 1;
        } else if matches!(ch, '\'' | '"') && items[start..index].trim().is_empty() {
            quote = Some(ch);
        }
    }
    if !items[start..].trim().is_empty() {
        match scalar(&items[start..]) {
            Ok(value) => values.push(value),
            Err(e) => return Err(e),
        }
    }
    Ok(values)
}

/// Parse the supported YAML subset, keeping numeric fields as strings for validation by callers.
pub(super) fn parse(text: &str) -> Result<(Value, String), String> {
    parse_fields(text, false)
}

/// Read only the fields used by the skill catalog.
pub(super) fn parse_skill(text: &str) -> Result<(Value, String), String> {
    parse_fields(text, true)
}

fn parse_fields(text: &str, skill: bool) -> Result<(Value, String), String> {
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return Err("missing leading ---".into());
    }
    let mut lines = lines.peekable();
    let mut fields = Map::new();
    loop {
        let Some(line) = lines.next() else {
            return Err("missing closing ---".into());
        };
        if line == "---" {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some((key, raw)) = line.split_once(':') else {
            return Err("expected key: value".into());
        };
        if skill
            && !matches!(key, "name" | "description")
            && !key.trim().is_empty()
            && !key.starts_with(char::is_whitespace)
        {
            while lines
                .next_if(|s| {
                    s.is_empty() || s.starts_with(char::is_whitespace) || s.starts_with("- ")
                })
                .is_some()
            {}
            continue;
        }
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || fields.contains_key(key)
        {
            return Err(format!("invalid or duplicate field {key}"));
        }
        let raw = raw.trim();
        let value = if key == "description" && matches!(raw, ">" | "|") {
            let mut block = Vec::new();
            while let Some(line) = lines.next_if(|s| s.starts_with(' ') || s.is_empty()) {
                block.push(line.trim());
            }
            Value::String(
                block
                    .join(if raw == ">" { " " } else { "\n" })
                    .trim()
                    .to_owned(),
            )
        } else if raw.is_empty() {
            let mut values = Vec::new();
            while let Some(line) = lines.next_if(|s| s.trim_start().starts_with("- ")) {
                match scalar(&line.trim_start()[2..]) {
                    Ok(item) => values.push(Value::String(item)),
                    Err(e) => return Err(e),
                }
            }
            if values.is_empty() {
                return Err(format!("missing value for {key}"));
            }
            Value::Array(values)
        } else if raw.starts_with('[') {
            match inline_list(raw) {
                Ok(items) => Value::from(items),
                Err(e) => return Err(e),
            }
        } else {
            match scalar(raw) {
                Ok(item) => Value::String(item),
                Err(e) => return Err(e),
            }
        };
        fields.insert(key.into(), value);
    }
    for key in ["name", "description"] {
        if fields
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(format!("missing or invalid {key}"));
        }
    }
    let body = lines.collect::<Vec<_>>().join("\n");
    if body.trim().is_empty() {
        return Err("missing instructions".into());
    }
    Ok((Value::Object(fields), body.trim().to_owned()))
}

fn sensitive(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        matches!(
            name.as_str(),
            ".env" | "id_rsa" | "id_ed25519" | "credentials"
        ) || name.starts_with(".env.")
            || name.ends_with(".pem")
            || name.ends_with(".key")
    })
}

/// Resolve each read against a pinned canonical directory, including after catalog discovery.
pub(super) fn read_text(root: &Path, file: &Path) -> Result<String, String> {
    const LIMIT: u64 = 5 * 1024 * 1024;
    if file
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || sensitive(file)
    {
        return Err("unsafe file path".into());
    }
    let path = match root.join(file).canonicalize() {
        Ok(p) => p,
        Err(e) => return Err(e.to_string()),
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return Err("path escapes its directory".into());
    };
    if sensitive(relative) || !path.is_file() {
        return Err("expected a regular, non-sensitive file".into());
    }
    let input = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => return Err(e.to_string()),
    };
    let mut text = String::new();
    if let Err(e) = input.take(LIMIT + 1).read_to_string(&mut text) {
        return Err(e.to_string());
    }
    if text.len() as u64 > LIMIT || text.contains('\0') {
        return Err("expected a text file up to 5 MiB".into());
    }
    if let Some(kind) = detect_secret(&text) {
        return Err(format!("content withheld because it resembles a {kind}"));
    }
    Ok(text)
}

/// Visit user entries first so valid project entries can replace them. Never follow a
/// project catalog symlink into another workspace or a user's private directories.
pub(super) fn discover(
    cwd: &Path,
    home: &Path,
    kind: &str,
    mut load: impl FnMut(&Path, &Path) -> Result<(), String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for base in [home, cwd] {
        let base = match base.canonicalize() {
            Ok(path) => path,
            Err(e) => {
                warnings.push(format!("{}: {e}", base.display()));
                continue;
            }
        };
        let folder = base.join(".ronin").join(kind);
        let entries = match fs::read_dir(&folder) {
            Ok(entries) if folder.canonicalize().is_ok_and(|path| path == folder) => entries,
            Ok(_) => {
                warnings.push(format!("{}: symlinked catalog refused", folder.display()));
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warnings.push(format!("{}: {e}", folder.display()));
                continue;
            }
        };
        let mut paths = Vec::<PathBuf>::new();
        for entry in entries {
            match entry {
                Ok(entry) => paths.push(entry.path()),
                Err(e) => warnings.push(format!("{}: {e}", folder.display())),
            }
        }
        paths.sort();
        for path in paths {
            if let Err(e) = load(&folder, &path) {
                warnings.push(format!("{}: {e}", path.display()));
            }
        }
    }
    warnings
}

pub(super) fn valid_pattern(pattern: &str) -> bool {
    !pattern.is_empty()
        && pattern
            .strip_suffix('*')
            .map_or(pattern, |s| s)
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(super) fn matches_tool(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simple_metadata() {
        for (style, description) in [(">", "two lines"), ("|", "two\nlines")] {
            for list in ["[a, 'b*', \"x,y\"]", "\n  - a\n  - 'b*'\n  - \"x,y\""] {
                let text=format!("---\nname: 'a''b'\ndescription: {style}\n  two\n  lines\ntools: {list}\n---\nbody\n").replace('\n',"\r\n");
                let Ok((fields, body)) = parse(&text) else {
                    panic!("invalid metadata")
                };
                assert_eq!(fields["name"], "a'b");
                assert_eq!(fields["description"], description);
                assert_eq!(fields["tools"], serde_json::json!(["a", "b*", "x,y"]));
                assert_eq!(body, "body");
            }
        }
    }
    #[test]
    fn rejects_unsupported_syntax() {
        for extra in [
            "allowed-tools: read",
            "name: other",
            "  nested: mapping",
            "tools: [x",
            "tools: {x: y}",
            "key: \"bad",
            "x:\n  key: value",
            "bad",
        ] {
            assert!(parse(&format!("---\nname: a\ndescription: b\n{extra}\n---\nx")).is_err());
        }
        assert!(parse("---\nname: x\ndescription: y").is_err());
    }
}
