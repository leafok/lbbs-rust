/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Reserved-word regular-expression filter, ported from `src/deny_reg.c` (v1.14.2).
//!
//! The file holds one extra caseless pattern per line. Registration also asks three fixed
//! format patterns: a username, an email address and a QQ number. An empty word file allows
//! everything; a missing or broken one is a startup refusal in `main.c:340-344`.

use std::path::Path;

use regex::Regex;

const MAX_PATTERN_LEN: usize = 63;
const MAX_PATTERN_CNT: usize = 1000;

#[derive(Debug)]
pub enum DenyRegError {
    Unreadable(String),
    Truncated { line: usize, len: usize },
    Overflow,
    Compile(String),
}

impl std::fmt::Display for DenyRegError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DenyRegError::Unreadable(cause) => write!(f, "{cause}"),
            DenyRegError::Truncated { line, len } => {
                write!(f, "Data line {line} (len={len}) is truncated")
            }
            DenyRegError::Overflow => write!(f, "Pattern count exceeds {MAX_PATTERN_CNT}"),
            DenyRegError::Compile(cause) => write!(f, "regex compile error: {cause}"),
        }
    }
}

impl std::error::Error for DenyRegError {}

/// `deny_reg_load()` + `deny_reg_compile()`.
pub struct DenyReg {
    words: Option<Regex>,
    username: Regex,
    email: Regex,
    qq: Regex,
}

impl DenyReg {
    /// The state a daemon holds until the startup file is loaded.
    pub fn empty() -> Self {
        let fixed = |pattern: &str| Regex::new(pattern).expect("fixed deny-reg pattern");
        Self {
            words: None,
            username: fixed(r"^[A-Za-z][A-Za-z0-9_]{4,11}$"),
            email: fixed(r"^[A-Za-z0-9_.-]+@([A-Za-z0-9-]+[.])+[A-Za-z0-9-]+$"),
            qq: fixed(r"^[0-9]{5,11}$"),
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, DenyRegError> {
        let bytes = std::fs::read(path.as_ref()).map_err(|e| {
            DenyRegError::Unreadable(format!("fopen({}) error: {e}", path.as_ref().display()))
        })?;

        let mut joined = String::new();
        let mut count = 0usize;
        for (index, raw) in bytes.split(|&b| b == b'\n').enumerate() {
            let mut line = raw;
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if line.is_empty() {
                continue;
            }
            if line.len() > MAX_PATTERN_LEN {
                return Err(DenyRegError::Truncated {
                    line: index,
                    len: line.len(),
                });
            }
            count += 1;
            if count > MAX_PATTERN_CNT {
                return Err(DenyRegError::Overflow);
            }
            if !joined.is_empty() {
                joined.push('|');
            }
            joined.push('(');
            joined.push_str(&String::from_utf8_lossy(line));
            joined.push(')');
        }

        let words = if joined.is_empty() {
            None
        } else {
            Some(
                regex::RegexBuilder::new(&joined)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| DenyRegError::Compile(e.to_string()))?,
            )
        };

        let fixed =
            |pattern: &str| Regex::new(pattern).map_err(|e| DenyRegError::Compile(e.to_string()));
        Ok(Self {
            words,
            username: fixed(r"^[A-Za-z][A-Za-z0-9_]{4,11}$")?,
            email: fixed(r"^[A-Za-z0-9_.-]+@([A-Za-z0-9-]+[.])+[A-Za-z0-9-]+$")?,
            qq: fixed(r"^[0-9]{5,11}$")?,
        })
    }

    /// `check_deny_reg()`: true means the text is reserved.
    pub fn denied(&self, text: &str) -> bool {
        self.words.as_ref().is_some_and(|re| re.is_match(text))
    }

    /// `check_deny_reg_regex(DENY_REG_REGEX_USERNAME, ...)`.
    pub fn username_ok(&self, text: &str) -> bool {
        self.username.is_match(text)
    }

    pub fn email_ok(&self, text: &str) -> bool {
        self.email.is_match(text)
    }

    pub fn qq_ok(&self, text: &str) -> bool {
        self.qq.is_match(text)
    }
}

#[cfg(test)]
#[path = "../tests/test_deny_reg.rs"]
mod tests;
