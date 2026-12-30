//! Keep the original bytes authoritative. YAML parsing validates a splice,
//! but a serializer never rewrites the rest of the document.
use anyhow::{Context, Result, ensure};
use serde_yaml::{Mapping, Value};
use std::ops::Range;

#[derive(Clone)]
pub struct Document {
    raw: String,
    header: Option<Range<usize>>,
    body: usize,
    fields: Mapping,
}

impl Document {
    pub fn parse(input: &str) -> Result<Self> {
        let mut doc = Self {
            raw: input.into(),
            header: None,
            body: 0,
            fields: Mapping::new(),
        };
        let mut lines = input.split_inclusive('\n');
        let first = lines.next().unwrap_or_default();
        // Accept an optional UTF-8 signature without shifting byte offsets.
        if first
            .trim_end()
            .strip_prefix('﻿')
            .unwrap_or(first.trim_end())
            != "---"
        {
            return Ok(doc);
        }
        let mut end = first.len();
        for line in lines {
            if line.trim_end() == "---" {
                let header = first.len()..end;
                let yaml = &input[header.clone()];
                if !yaml
                    .lines()
                    .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
                {
                    doc.fields = serde_yaml::from_str(yaml).context("invalid frontmatter")?;
                }
                doc.header = Some(header);
                doc.body = end + line.len();
                return Ok(doc);
            }
            end += line.len();
        }
        anyhow::bail!("missing closing frontmatter delimiter")
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }
    pub fn body(&self) -> &str {
        &self.raw[self.body..]
    }
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    /// Set or remove a top-level string. Reject ambiguous/multiline targets
    /// instead of consuming indentation, anchors or neighboring comments.
    pub fn patch(&mut self, key: &str, value: Option<&str>) -> Result<()> {
        ensure!(
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "invalid key {key:?}. Use ASCII letters, digits, underscores or hyphens"
        );
        let old = self.field(key);
        if old.and_then(Value::as_str) == value && (value.is_some() || old.is_none()) {
            return Ok(());
        }
        let newline = if self
            .raw
            .split_inclusive('\n')
            .next()
            .is_some_and(|s| s.ends_with("\r\n"))
        {
            "\r\n"
        } else {
            "\n"
        };
        let mut next = self.raw.clone();
        let mut expected = self.fields.clone();
        let encoded = if let Some(text) = value {
            expected.insert(key.into(), text.into());
            encode(text)?
        } else {
            expected.remove(key);
            String::new()
        };

        if let Some(old) = old {
            let header = self.header.clone().unwrap();
            let mut offset = header.start;
            let mut target = None;
            for line in self.raw[header].split_inclusive('\n') {
                let start = offset;
                offset += line.len();
                let Some((name, rest)) = line.split_once(':') else {
                    continue;
                };
                if name.starts_with(char::is_whitespace)
                    || ![key, &format!("'{key}'"), &format!("\"{key}\"")].contains(&name.trim_end())
                {
                    continue;
                }
                ensure!(
                    target.is_none(),
                    "ambiguous field {key}. Keep one top-level definition"
                );
                let rest = rest.trim_end_matches(['\r', '\n']);
                let scalar = rest.trim_start();
                // Only a '#' outside the complete scalar begins a comment.
                let comment = scalar.match_indices('#').find_map(|(i, _)| {
                    let prefix = &scalar[..i];
                    ((i == 0 || prefix.ends_with(char::is_whitespace))
                        && matches_value(prefix, old))
                    .then_some(i)
                });
                let token = scalar[..comment.unwrap_or(scalar.len())].trim_end();
                ensure!(
                    !token.starts_with(['>', '|', '*', '&', '!', '[', '{'])
                        && matches_value(token, old),
                    "unsupported field {key}. Use a single-line scalar without tags, aliases or anchors"
                );
                let pos = start + name.len() + 1 + rest.len() - scalar.len();
                let change = if value.is_none() {
                    if let Some(i) = comment {
                        (start..pos + i, String::new())
                    } else {
                        (start..offset, String::new())
                    }
                } else {
                    let space = if rest.is_empty() { " " } else { "" };
                    let tail = if comment == Some(0) { " " } else { "" };
                    (pos..pos + token.len(), format!("{space}{encoded}{tail}"))
                };
                target = Some(change);
            }
            let (range, text) = target.with_context(|| {
                format!("unsupported frontmatter layout for {key}. Put the key on its own unindented line")
            })?;
            next.replace_range(range, &text);
        } else {
            let line = format!("{key}: {encoded}{newline}");
            if let Some(range) = &self.header {
                next.insert_str(range.end, &line)
            } else {
                next.insert_str(0, &format!("---{newline}{line}---{newline}"))
            }
        }
        let edited = Self::parse(&next)?;
        ensure!(
            edited.fields == expected && edited.body() == self.body(),
            "unsafe patch to {key} would alter other fields or the body. Edit the note manually"
        );
        *self = edited;
        Ok(())
    }
}

fn matches_value(token: &str, old: &Value) -> bool {
    if token.trim().is_empty() {
        return old.is_null();
    }
    serde_yaml::from_str::<Value>(token).is_ok_and(|v| v == *old)
}

fn encode(text: &str) -> Result<String> {
    if !text.is_empty()
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        && matches_value(text, &Value::String(text.into()))
    {
        Ok(text.into())
    } else {
        Ok(serde_json::to_string(text)?)
    }
}
