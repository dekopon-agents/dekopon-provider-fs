use dekopon_provider_sdk::provider::Usage;
use dekopon_provider_sdk::provider::workspace::EntryKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub(crate) const USAGE: &str =
    "fs find [PATH]... [-maxdepth N] [-type f|d] [-name GLOB] [-path GLOB] [-o] [-print]";

/// An ordered test, operator or action in a find expression.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum FindTerm {
    MaxDepth(u32),
    File,
    Directory,
    Name(String),
    Path(String),
    Or,
    Print,
}

pub(crate) fn is_path(word: &str) -> bool {
    word == "-" || (!word.starts_with('-') && !matches!(word, "!" | "(" | ")" | ","))
}

pub(crate) fn validate(terms: &[FindTerm]) -> Result<(), &'static str> {
    if !terms.is_empty()
        && terms
            .split(|term| *term == FindTerm::Or)
            .any(<[_]>::is_empty)
    {
        return Err("-o needs an expression on both sides");
    }
    Ok(())
}

pub(crate) fn parse(words: Vec<String>) -> Result<Vec<FindTerm>, Usage> {
    let usage = |reason: &str| Usage::new(format!("fs find: {reason}\nUsage: {USAGE}"));
    let mut terms = Vec::new();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .ok_or_else(|| usage(&format!("{word} needs an argument")))
        };
        terms.push(match word.as_str() {
            "-maxdepth" => {
                let depth = value()?;
                if depth.starts_with('+') {
                    return Err(usage(&format!(
                        "-maxdepth needs a nonnegative integer, got '{depth}'"
                    )));
                }
                FindTerm::MaxDepth(depth.parse().map_err(|error| {
                    usage(&format!(
                        "-maxdepth needs a nonnegative integer, got '{depth}' ({error})"
                    ))
                })?)
            }
            "-type" => match value()?.as_str() {
                "f" => FindTerm::File,
                "d" => FindTerm::Directory,
                other => return Err(usage(&format!("-type needs f or d, got '{other}'"))),
            },
            "-name" => FindTerm::Name(value()?),
            "-path" => FindTerm::Path(value()?),
            "-o" => FindTerm::Or,
            "-print" => FindTerm::Print,
            other => return Err(usage(&format!("unsupported expression '{other}'"))),
        });
    }
    validate(&terms).map_err(usage)?;
    Ok(terms)
}

pub(crate) struct Expression<'a> {
    terms: &'a [FindTerm],
    implicit_print: bool,
    pub(crate) max_depth: u32,
}

impl<'a> Expression<'a> {
    pub(crate) fn new(terms: &'a [FindTerm]) -> Self {
        let mut max_depth = u32::MAX;
        for term in terms {
            if let FindTerm::MaxDepth(depth) = term {
                max_depth = *depth;
            }
        }
        Self {
            terms,
            implicit_print: !terms.contains(&FindTerm::Print),
            max_depth,
        }
    }

    /// Both AND and OR short-circuit. Every -print reached is an action that returns true.
    pub(crate) fn prints(&self, path: &str, kind: EntryKind) -> usize {
        let mut prints = 0;
        let matched = self
            .terms
            .split(|term| *term == FindTerm::Or)
            .any(|branch| {
                branch.iter().all(|term| match term {
                    FindTerm::File => matches!(kind, EntryKind::File),
                    FindTerm::Directory => matches!(kind, EntryKind::Directory),
                    FindTerm::Name(pattern) => {
                        let trimmed = path.trim_end_matches('/');
                        let name = if trimmed.is_empty() {
                            "/"
                        } else {
                            trimmed.rsplit('/').next().unwrap_or(trimmed)
                        };
                        glob(pattern, name)
                    }
                    FindTerm::Path(pattern) => glob(pattern, path),
                    FindTerm::Print => {
                        prints += 1;
                        true
                    }
                    FindTerm::MaxDepth(_) => true,
                    FindTerm::Or => false,
                })
            });
        prints + usize::from(self.implicit_print && matched)
    }
}

/// Shell globs with no special treatment of slashes or leading dots. On mismatch only
/// the last star needs to consume another character, so the matcher never recurses.
fn glob(pattern: &str, text: &str) -> bool {
    let mut pattern = pattern.chars();
    let mut text = text.chars();
    let mut star = None;
    loop {
        let token = pattern.next();
        if token == Some('*') {
            star = Some((pattern.clone(), text.clone()));
            continue;
        }
        let matches = match (token, text.next()) {
            (None, None) => return true,
            (Some('?'), Some(_)) => true,
            (Some('\\'), Some(c)) => pattern.next() == Some(c),
            (Some('['), Some(c)) => class(&mut pattern, c).unwrap_or(c == '['),
            (Some(literal), Some(c)) => literal == c,
            _ => false,
        };
        if !matches {
            let Some((suffix, start)) = &mut star else {
                return false;
            };
            if start.next().is_none() {
                return false;
            }
            pattern = suffix.clone();
            text = start.clone();
        }
    }
}

/// A bracket expression, or None for a literal '[' without a closing ']'.
fn class(pattern: &mut std::str::Chars<'_>, c: char) -> Option<bool> {
    let mut chars = pattern.clone();
    let negated = chars.as_str().starts_with(['!', '^']);
    if negated {
        chars.next();
    }
    let mut matched = false;
    loop {
        if let Some((name, rest)) = chars
            .as_str()
            .strip_prefix("[:")
            .and_then(|s| s.split_once(":]"))
        {
            matched |= match name {
                "alnum" => c.is_alphanumeric(),
                "alpha" => c.is_alphabetic(),
                "blank" => matches!(c, ' ' | '\t'),
                "cntrl" => c.is_control(),
                "digit" => c.is_ascii_digit(),
                "graph" => !c.is_control() && !c.is_whitespace(),
                "lower" => c.is_lowercase(),
                "print" => !c.is_control(),
                "punct" => !c.is_control() && !c.is_whitespace() && !c.is_alphanumeric(),
                "space" => c.is_whitespace(),
                "upper" => c.is_uppercase(),
                "xdigit" => c.is_ascii_hexdigit(),
                _ => return Some(false),
            };
            chars = rest.chars();
        } else {
            let first = literal(&mut chars)?;
            if chars.as_str().starts_with('-') && !chars.as_str().starts_with("-]") {
                chars.next();
                matched |= (first..=literal(&mut chars)?).contains(&c);
            } else {
                matched |= c == first;
            }
        }
        if chars.as_str().starts_with(']') {
            chars.next();
            *pattern = chars;
            return Some(matched != negated);
        }
    }
}

fn literal(chars: &mut std::str::Chars<'_>) -> Option<char> {
    match chars.next()? {
        '\\' => chars.next(),
        c => Some(c),
    }
}
