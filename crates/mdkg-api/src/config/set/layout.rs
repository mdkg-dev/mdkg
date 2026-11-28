//! A change of one key, made in the config file's own bytes: the key's
//! member is replaced, inserted or removed where it stands, and every other
//! byte stays as it was written. A one-line object stays on one line, a
//! hand-chosen indentation stays, and a branch that changed another key
//! merges cleanly. A new member takes its siblings' layout: their
//! indentation, their separator after the key, the file's line ending, and
//! one line or a line each as the object it joins has them.
//!
//! The edited bytes are read back and must be the changed config; anything
//! else is refused, so a change is never written as a rewrite of the file.

use serde_json::Value;
use serde_json::ser::{Formatter, PrettyFormatter, Serializer};
use std::io;

/// A JSON value's place in the text: `[start, end)` byte offsets, and an
/// object's members.
struct Span {
    start: usize,
    end: usize,
    /// Empty unless the value is an object.
    members: Vec<Member>,
}

struct Member {
    key: String,
    key_start: usize,
    key_end: usize,
    value: Span,
}

/// Reads the spans of a JSON text. The text has already been parsed as
/// strict JSON, so this only needs to find where things are; it still
/// fails, never panics, on anything it doesn't expect.
struct Scanner<'a> {
    text: &'a [u8],
    at: usize,
}

const MAX_NESTING: usize = 128;

impl Scanner<'_> {
    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.text.get(self.at) {
            self.at += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.text.get(self.at) == Some(&byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!(
                "expected `{}` at byte {}",
                char::from(byte),
                self.at
            ))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Span, String> {
        if depth > MAX_NESTING {
            return Err("the config nests too deeply".to_owned());
        }
        self.ws();
        let start = self.at;
        let mut members = Vec::new();
        match self.text.get(self.at) {
            Some(b'{') => {
                self.at += 1;
                self.ws();
                if self.text.get(self.at) == Some(&b'}') {
                    self.at += 1;
                } else {
                    loop {
                        self.ws();
                        let key_start = self.at;
                        self.string()?;
                        let key_end = self.at;
                        let key = serde_json::from_slice(&self.text[key_start..key_end])
                            .map_err(|e| format!("a key at byte {key_start}: {e}"))?;
                        self.ws();
                        self.expect(b':')?;
                        let value = self.value(depth + 1)?;
                        members.push(Member {
                            key,
                            key_start,
                            key_end,
                            value,
                        });
                        self.ws();
                        if self.text.get(self.at) == Some(&b',') {
                            self.at += 1;
                        } else {
                            self.expect(b'}')?;
                            break;
                        }
                    }
                }
            }
            Some(b'[') => {
                self.at += 1;
                self.ws();
                if self.text.get(self.at) == Some(&b']') {
                    self.at += 1;
                } else {
                    loop {
                        self.value(depth + 1)?;
                        self.ws();
                        if self.text.get(self.at) == Some(&b',') {
                            self.at += 1;
                        } else {
                            self.expect(b']')?;
                            break;
                        }
                    }
                }
            }
            Some(b'"') => self.string()?,
            Some(_) => {
                // A number, true, false or null: up to the next delimiter.
                while let Some(b) = self.text.get(self.at) {
                    if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                        break;
                    }
                    self.at += 1;
                }
                if self.at == start {
                    return Err(format!("expected a value at byte {start}"));
                }
            }
            None => return Err("the config ends early".to_owned()),
        }
        Ok(Span {
            start,
            end: self.at,
            members,
        })
    }

    fn string(&mut self) -> Result<(), String> {
        self.expect(b'"')?;
        loop {
            match self.text.get(self.at) {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(());
                }
                Some(b'\\') => self.at += 2,
                Some(_) => self.at += 1,
                None => return Err("a string isn't closed".to_owned()),
            }
        }
    }
}

/// The text's layout conventions, read from the text itself.
struct Style<'a> {
    text: &'a [u8],
    /// `\r\n` when the text has one, else `\n`.
    newline: &'static str,
    /// One level of indentation: the first indented line's.
    unit: String,
}

impl<'a> Style<'a> {
    fn of(text: &'a [u8]) -> Self {
        let newline = if text.windows(2).any(|w| w == b"\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let unit = text
            .split(|&b| b == b'\n')
            .skip(1)
            .find_map(|line| {
                let n = line
                    .iter()
                    .take_while(|&&b| b == b' ' || b == b'\t')
                    .count();
                (n > 0 && line.len() > n).then(|| String::from_utf8_lossy(&line[..n]).into_owned())
            })
            .unwrap_or_else(|| "  ".to_owned());
        Self {
            text,
            newline,
            unit,
        }
    }

    /// The leading whitespace of the line holding byte `at`.
    fn indent(&self, at: usize) -> String {
        let line = self.text[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        let n = self.text[line..]
            .iter()
            .take_while(|&&b| b == b' ' || b == b'\t')
            .count();
        String::from_utf8_lossy(&self.text[line..line + n]).into_owned()
    }

    fn has_newline(&self, from: usize, to: usize) -> bool {
        self.text[from..to].contains(&b'\n')
    }

    /// Whether an object's members each start a line: there's a line break
    /// before its first member. An empty object counts as one when the
    /// object holding it does.
    fn block(&self, object: &Span, parent_block: bool) -> bool {
        match object.members.first() {
            Some(first) => self.has_newline(object.start, first.key_start),
            None => parent_block,
        }
    }

    /// `value` as it's written at a place: a line each, indented from
    /// `indent`, in block layout; on one line with a space after each `,`
    /// and `:` otherwise.
    fn render(&self, value: &Value, block: bool, indent: &str) -> Result<String, String> {
        let mut out = Vec::new();
        let written = if block && !is_scalar(value) {
            let mut ser = Serializer::with_formatter(
                &mut out,
                PrettyFormatter::with_indent(self.unit.as_bytes()),
            );
            serde::Serialize::serialize(value, &mut ser)
        } else {
            let mut ser = Serializer::with_formatter(&mut out, Spaced);
            serde::Serialize::serialize(value, &mut ser)
        };
        written.map_err(|e| e.to_string())?;
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        // JSON strings never hold a raw line break, so each one here is
        // the layout's.
        Ok(text.replace('\n', &format!("{}{indent}", self.newline)))
    }
}

fn is_scalar(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => true,
    }
}

/// One line, with a space after each `,` and `:`, as hand-written compact
/// objects in configs are (`{"glob": "Cargo.toml", "mode": "shared"}`).
struct Spaced;

impl Formatter for Spaced {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

/// The config's bytes with the member at `parts` changed so the file reads
/// as `after`: replaced when it's there and `after` has it, inserted when
/// it isn't (with any objects on the way that `after` adds), removed when
/// `after` hasn't it. Everything else is kept byte for byte. An error names
/// why no such edit could be made.
pub(crate) fn splice(text: &[u8], parts: &[String], after: &Value) -> Result<Vec<u8>, String> {
    let mut scanner = Scanner { text, at: 0 };
    let root = scanner.value(0)?;
    scanner.ws();
    if scanner.at != text.len() {
        return Err(format!(
            "unexpected text after the config at byte {}",
            scanner.at
        ));
    }
    if text.get(root.start) != Some(&b'{') {
        return Err("the config isn't a JSON object".to_owned());
    }
    let style = Style::of(text);
    let (at, replacement) = edit(&style, &root, true, parts, after, 0)?;
    let mut out = Vec::with_capacity(text.len() + replacement.len());
    out.extend_from_slice(&text[..at.0]);
    out.extend_from_slice(replacement.as_bytes());
    out.extend_from_slice(&text[at.1..]);
    let read: Value = serde_json::from_slice(&out)
        .map_err(|e| format!("the edited config doesn't read back as JSON: {e}"))?;
    if read != *after {
        return Err("the edited config doesn't read back as the change".to_owned());
    }
    Ok(out)
}

/// The byte range to replace in `object`, which is at `parts[..depth]`,
/// and its new text.
fn edit(
    style: &Style<'_>,
    object: &Span,
    parent_block: bool,
    parts: &[String],
    after: &Value,
    depth: usize,
) -> Result<((usize, usize), String), String> {
    let name = &parts[depth];
    let here = super::pointer(&parts[..=depth]);
    let block = style.block(object, parent_block);
    let found = object.members.iter().position(|m| m.key == *name);
    match (found, after.pointer(&here)) {
        (Some(i), Some(new)) if depth + 1 < parts.len() => {
            let member = &object.members[i];
            if !matches!(new, Value::Object(_)) || style.text.get(member.value.start) != Some(&b'{')
            {
                return Err(format!(
                    "{name} isn't an object on both sides of the change"
                ));
            }
            edit(style, &member.value, block, parts, after, depth + 1)
        }
        (Some(i), Some(new)) => {
            let member = &object.members[i];
            let old = &member.value;
            // A value written over lines stays over lines; one written on
            // one line stays on one, unless it was a scalar or an empty
            // object or array in an object laid out a line per member.
            let lines =
                style.has_newline(old.start, old.end) || (block && holds_nothing(style.text, old));
            let text = style.render(new, lines, &style.indent(member.key_start))?;
            Ok(((old.start, old.end), text))
        }
        (Some(i), None) => {
            let members = &object.members;
            let range = if members.len() == 1 {
                (object.start + 1, object.end - 1)
            } else if i > 0 {
                (members[i - 1].value.end, members[i].value.end)
            } else {
                // The first member and its comma. When the next member
                // starts its own line, what's before it is kept and what
                // was before the first member goes, so the next member's
                // line is left as it was.
                let comma = members[0].value.end
                    + style.text[members[0].value.end..members[1].key_start]
                        .iter()
                        .position(|&b| b == b',')
                        .ok_or("no comma after the first member")?
                    + 1;
                if style.has_newline(comma, members[1].key_start) {
                    (object.start + 1, comma)
                } else {
                    (members[0].key_start, members[1].key_start)
                }
            };
            Ok((range, String::new()))
        }
        (None, Some(new)) => insert(style, object, block, name, new),
        (None, None) => Err(format!("{name} is in neither the config nor the change")),
    }
}

/// Whether the value's text is a scalar, `{}` or `[]`.
fn holds_nothing(text: &[u8], span: &Span) -> bool {
    match text.get(span.start) {
        Some(b'{' | b'[') => text[span.start + 1..span.end - 1]
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')),
        _ => true,
    }
}

/// A new member `name: value` at the end of `object`, laid out as its
/// siblings are.
fn insert(
    style: &Style<'_>,
    object: &Span,
    block: bool,
    name: &str,
    value: &Value,
) -> Result<((usize, usize), String), String> {
    let key = serde_json::to_string(name).map_err(|e| e.to_string())?;
    let Some(last) = object.members.last() else {
        // An empty object: its inner whitespace gives way to the member.
        let range = (object.start + 1, object.end - 1);
        if !block {
            return Ok((range, format!("{key}: {}", style.render(value, false, "")?)));
        }
        let outer = style.indent(object.start);
        let inner = format!("{outer}{}", style.unit);
        let nl = style.newline;
        let value = style.render(value, true, &inner)?;
        return Ok((range, format!("{nl}{inner}{key}: {value}{nl}{outer}")));
    };
    // The separator after a key, as the last sibling has it.
    let gap = &style.text[last.key_end..last.value.start];
    let colon = if gap.contains(&b'\n') {
        ": ".to_owned()
    } else {
        String::from_utf8_lossy(gap).into_owned()
    };
    let at = last.value.end;
    if block {
        let indent = style.indent(last.key_start);
        let value = style.render(value, true, &indent)?;
        Ok((
            (at, at),
            format!(",{}{indent}{key}{colon}{value}", style.newline),
        ))
    } else {
        let between = match object.members.len() {
            1 => ", ".to_owned(),
            n => {
                let prev = &object.members[n - 2];
                String::from_utf8_lossy(&style.text[prev.value.end..last.key_start]).into_owned()
            }
        };
        let value = style.render(value, false, "")?;
        Ok(((at, at), format!("{between}{key}{colon}{value}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parts(key: &str) -> Vec<String> {
        key.split('.').map(str::to_owned).collect()
    }

    /// `text` changed so `key` reads `new` (absent for None).
    fn changed(text: &str, key: &str, new: Option<Value>) -> String {
        let mut after: Value = serde_json::from_str(text).unwrap();
        let parts = parts(key);
        let (last, path) = parts.split_last().unwrap();
        let mut at = &mut after;
        for p in path {
            at = at
                .as_object_mut()
                .unwrap()
                .entry(p.clone())
                .or_insert_with(|| json!({}));
        }
        let map = at.as_object_mut().unwrap();
        match new {
            Some(v) => {
                map.insert(last.clone(), v);
            }
            None => {
                map.remove(last);
            }
        }
        String::from_utf8(splice(text.as_bytes(), &parts, &after).expect("spliced")).unwrap()
    }

    const HAND: &str = r#"{
    "format_version": "0.7",
    "coordination": {
        "leases": [{"glob": "Cargo.toml", "mode": "shared"}, {"glob": "docs/**", "mode": "shared"}],
        "messages": {"retention": 30, "ack_grace_days": 7}
    },
    "affected": {"rules": [{"path": "src/a.rs", "targets": ["a"]}]},
    "agents": {
        "defaults": {
            "timeout": 600
        }
    }
}
"#;

    #[test]
    fn a_value_is_replaced_where_it_stands() {
        let out = changed(HAND, "coordination.messages.ack_grace_days", Some(json!(3)));
        assert_eq!(
            out,
            HAND.replace("\"ack_grace_days\": 7", "\"ack_grace_days\": 3")
        );
        let out = changed(HAND, "agents.defaults.timeout", Some(json!(60)));
        assert_eq!(out, HAND.replace("\"timeout\": 600", "\"timeout\": 60"));
    }

    #[test]
    fn a_new_key_takes_its_siblings_layout() {
        // A line per member, at the siblings' indentation.
        let out = changed(
            HAND,
            "agents.defaults.env",
            Some(json!({"allow": ["A", "B"]})),
        );
        assert_eq!(
            out,
            HAND.replace(
                "            \"timeout\": 600\n",
                "            \"timeout\": 600,\n            \"env\": {\n                \"allow\": [\n                    \"A\",\n                    \"B\"\n                ]\n            }\n",
            )
        );
        // On the one line of a one-line object.
        let out = changed(
            HAND,
            "coordination.messages.human_hold_days",
            Some(json!(2)),
        );
        assert_eq!(
            out,
            HAND.replace(
                "\"ack_grace_days\": 7}",
                "\"ack_grace_days\": 7, \"human_hold_days\": 2}"
            )
        );
        // At the top level, with the objects on the way.
        let out = changed(HAND, "pack.limits.max", Some(json!(5)));
        assert_eq!(
            out,
            HAND.replace(
                "    }\n}\n",
                "    },\n    \"pack\": {\n        \"limits\": {\n            \"max\": 5\n        }\n    }\n}\n",
            )
        );
    }

    #[test]
    fn a_removed_key_takes_only_its_own_text() {
        // The next member keeps its line, whatever came before the first.
        let out = changed("{\"a\": 1,\n    \"b\": 2}", "a", None);
        assert_eq!(out, "{\n    \"b\": 2}");
        let out = changed("{\n  \"a\": 1,\n  \"b\": 2\n}\n", "a", None);
        assert_eq!(out, "{\n  \"b\": 2\n}\n");
        let out = changed(HAND, "format_version", None);
        assert_eq!(out, HAND.replace("    \"format_version\": \"0.7\",\n", ""));
        let out = changed(HAND, "coordination.messages.retention", None);
        assert_eq!(out, HAND.replace("\"retention\": 30, ", ""));
        let out = changed(HAND, "coordination.messages.ack_grace_days", None);
        assert_eq!(out, HAND.replace(", \"ack_grace_days\": 7", ""));
        let out = changed(HAND, "agents.defaults.timeout", None);
        assert_eq!(
            out,
            HAND.replace("{\n            \"timeout\": 600\n        }", "{}")
        );
        let out = changed(HAND, "affected", None);
        assert_eq!(
            out,
            HAND.replace(
                "    \"affected\": {\"rules\": [{\"path\": \"src/a.rs\", \"targets\": [\"a\"]}]},\n",
                ""
            )
        );
    }

    #[test]
    fn an_empty_object_opens_as_its_parent_is_laid_out() {
        let text = "{\n  \"agents\": {},\n  \"x\": {\"y\": {}}\n}\n";
        assert_eq!(
            changed(text, "agents.defaults", Some(json!({"timeout": 5}))),
            "{\n  \"agents\": {\n    \"defaults\": {\n      \"timeout\": 5\n    }\n  },\n  \"x\": {\"y\": {}}\n}\n"
        );
        assert_eq!(
            changed(text, "x.y.z", Some(json!([1, 2]))),
            "{\n  \"agents\": {},\n  \"x\": {\"y\": {\"z\": [1, 2]}}\n}\n"
        );
    }

    #[test]
    fn crlf_tabs_and_a_tight_colon_are_kept() {
        let text = "{\r\n\t\"a\":1,\r\n\t\"b\":{\"c\":2}\r\n}";
        assert_eq!(
            changed(text, "d", Some(json!({"e": true}))),
            "{\r\n\t\"a\":1,\r\n\t\"b\":{\"c\":2},\r\n\t\"d\":{\r\n\t\t\"e\": true\r\n\t}\r\n}"
        );
        assert_eq!(
            changed(text, "b.f", Some(json!(3))),
            "{\r\n\t\"a\":1,\r\n\t\"b\":{\"c\":2, \"f\":3}\r\n}"
        );
    }

    #[test]
    fn a_text_it_cant_edit_in_place_is_refused_with_the_reason() {
        let after = json!({"a": 1});
        let e = splice(b"[1]", &parts("a"), &after).unwrap_err();
        assert!(e.contains("isn't a JSON object"), "{e}");
        let e = splice(b"{\"a\": 0} x", &parts("a"), &after).unwrap_err();
        assert!(e.contains("after the config"), "{e}");
        let e = splice(b"{\"a\": ", &parts("a"), &after).unwrap_err();
        assert!(e.contains("ends early"), "{e}");
        // A change the edit wouldn't produce is never written.
        let e = splice(b"{\"a\": 0, \"b\": 1}", &parts("a"), &json!({"a": 1})).unwrap_err();
        assert!(e.contains("doesn't read back as the change"), "{e}");
    }
}
