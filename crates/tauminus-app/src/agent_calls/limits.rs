// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What `.tauminus/agents.yaml` says (#1187). The domain holds the rules; the
//! file is read here, since the domain takes no serde.

use std::fmt;

use serde::{Deserialize, Deserializer, de};
use tauminus_domain::agent_call::Limits;
use thiserror::Error;

/// Why `.tauminus/agents.yaml` cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{why}")]
pub struct LimitsError {
    /// Counted from 1.
    pub line: Option<usize>,
    pub why: String,
}

/// A YAML mapping of the optional keys `max_depth` and `max_children`. An
/// empty file is the defaults.
///
/// # Errors
/// Anything else, with the line when the parser knows it.
pub fn parse(text: &str) -> Result<Limits, LimitsError> {
    yaml_serde::from_str::<File>(text)
        .map(|file| file.0)
        .map_err(|error| LimitsError {
            line: error.location().map(|at| at.line()),
            why: error.to_string(),
        })
}

/// Reads one key. A key already taken is refused while the parser is still at
/// it, so that the error has its line.
struct Key {
    depth_taken: bool,
    children_taken: bool,
}

impl<'de> de::DeserializeSeed<'de> for Key {
    /// Whether it is `max_depth`; else it is `max_children`.
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_identifier(self)
    }
}

impl de::Visitor<'_> for Key {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("max_depth or max_children")
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<bool, E> {
        match key {
            "max_depth" if self.depth_taken => Err(E::duplicate_field("max_depth")),
            "max_depth" => Ok(true),
            "max_children" if self.children_taken => Err(E::duplicate_field("max_children")),
            "max_children" => Ok(false),
            _ => Err(E::unknown_field(key, &["max_depth", "max_children"])),
        }
    }
}

struct LimitsVisitor;

impl<'de> de::Visitor<'de> for LimitsVisitor {
    type Value = Limits;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a mapping of max_depth and max_children")
    }

    // An empty document.
    fn visit_none<E: de::Error>(self) -> Result<Limits, E> {
        Ok(Limits::default())
    }

    fn visit_unit<E: de::Error>(self) -> Result<Limits, E> {
        Ok(Limits::default())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Limits, A::Error> {
        let (mut depth, mut children) = (None, None);
        while let Some(is_depth) = map.next_key_seed(Key {
            depth_taken: depth.is_some(),
            children_taken: children.is_some(),
        })? {
            let slot = if is_depth { &mut depth } else { &mut children };
            *slot = Some(map.next_value::<u32>()?);
        }
        Ok(Limits {
            max_depth: depth.unwrap_or(Limits::default().max_depth),
            max_children: children,
        })
    }
}

/// [`Limits`] as the file gives them.
struct File(Limits);

impl<'de> Deserialize<'de> for File {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LimitsVisitor).map(File)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_empty_limits_file_is_two_levels_and_any_number_of_workers() {
        let defaults = Limits {
            max_depth: 2,
            max_children: None,
        };
        assert_eq!(Limits::default(), defaults);
        for text in ["", "\n", "# nothing here\n", "{}", "~\n", "---\n"] {
            assert_eq!(parse(text), Ok(defaults), "{text:?}");
        }
        assert_eq!(
            parse("max_depth: 2\nmax_children: 4\n"),
            Ok(Limits {
                max_depth: 2,
                max_children: Some(4)
            })
        );
        assert_eq!(
            parse("max_children: 0"),
            Ok(Limits {
                max_depth: 2,
                max_children: Some(0)
            })
        );
        assert_eq!(
            parse("max_depth: 4294967295"),
            Ok(Limits {
                max_depth: u32::MAX,
                max_children: None
            })
        );
    }

    #[test]
    fn an_invalid_limits_file_is_refused_with_its_line() {
        for (text, line, says) in [
            ("max_depth: 2\nmax_dept: 3\n", 2, "unknown field `max_dept`"),
            ("max_depth: 2\nmax_depth: 3\n", 2, "duplicate"),
            ("max_children: 1\nmax_children: 1\n", 2, "duplicate"),
            ("max_depth: -1\n", 1, "max_depth"),
            ("max_depth: 4294967296\n", 1, "max_depth"),
            ("max_depth: 1.5\n", 1, "max_depth"),
            ("max_depth: \"2\"\n", 1, "max_depth"),
            ("max_children:\n", 1, "max_children"),
            ("0: 3\n", 1, "unknown field"),
            ("- 1\n- 2\n", 1, "mapping"),
            ("two\n", 1, "mapping"),
        ] {
            let error = parse(text).expect_err(text);
            assert_eq!(error.line, Some(line), "{text:?}: {error}");
            assert!(error.why.contains(says), "{text:?}: {error}");
        }
        assert!(parse("max_depth: [").is_err());
        assert!(parse("max_depth: 1\n---\nmax_depth: 2\n").is_err());
    }
}
