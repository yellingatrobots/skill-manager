//! The well-known discovery index: `/.well-known/agent-skills/index.json`.

use crate::error::{Error, Result};
use crate::skill::{InvalidSkill, is_valid_name};
use serde::Deserialize;
use std::collections::BTreeMap;

pub const INDEX_PATH: &str = ".well-known/agent-skills/index.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub name: String,
    /// As published: absolute, or relative to the endpoint.
    pub url: String,
    /// The archive digest, `sha256:<hex>`.
    pub digest: String,
}

/// The archive entries of an index, split by whether their name can be a skill.
#[derive(Debug, Default)]
pub struct Index {
    pub entries: Vec<IndexEntry>,
    /// Entries reported and skipped: the name becomes a directory, so it must
    /// have the skill-name shape before anything is fetched or written.
    pub invalid: Vec<InvalidSkill>,
}

#[derive(Debug, Deserialize)]
struct RawIndex {
    #[serde(default)]
    skills: Vec<RawEntry>,
}

#[derive(Debug, Deserialize)]
struct RawEntry {
    name: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    url: Option<String>,
    digest: Option<String>,
}

/// Parses the index, keeping only archive entries that can actually be fetched.
pub fn parse_index(json: &str) -> Result<Index> {
    let raw: RawIndex = serde_json::from_str(json)
        .map_err(|error| Error::Network(format!("malformed well-known index: {error}")))?;

    let mut index = Index::default();
    for entry in raw.skills {
        if entry.kind.as_deref().is_some_and(|kind| kind != "archive") {
            continue;
        }
        if !is_valid_name(&entry.name) {
            index.invalid.push(InvalidSkill {
                reason: format!(
                    "index name `{}` is not a valid skill name: lowercase letters and digits, separated by single `-`",
                    entry.name
                ),
                name: entry.name,
            });
            continue;
        }
        let (Some(url), Some(digest)) = (entry.url, entry.digest) else {
            return Err(Error::Network(format!(
                "well-known index entry `{}` has no url or digest",
                entry.name
            )));
        };
        if crate::tree::Digest::parse(&digest).is_none() {
            return Err(Error::Network(format!(
                "well-known index entry `{}` has an unusable digest `{digest}`",
                entry.name
            )));
        }
        index.entries.push(IndexEntry {
            name: entry.name,
            url,
            digest,
        });
    }
    reject_duplicate_names(&mut index);
    assert!(
        index.entries.iter().all(|entry| is_valid_name(&entry.name)),
        "an index entry to fetch has the skill-name shape"
    );
    Ok(index)
}

/// One name listed twice is one identity with two archives: neither is fetched.
fn reject_duplicate_names(index: &mut Index) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &index.entries {
        *counts.entry(entry.name.clone()).or_default() += 1;
    }
    for (name, count) in counts {
        if count < 2 {
            continue;
        }
        index.entries.retain(|entry| entry.name != name);
        index.invalid.push(InvalidSkill {
            reason: format!("the index lists `{name}` {count} times"),
            name,
        });
    }
}

pub fn index_url(endpoint: &str) -> String {
    join(endpoint, INDEX_PATH)
}

/// Resolves an index `url`, which may be absolute or endpoint-relative.
pub fn archive_url(endpoint: &str, url: &str) -> String {
    if url.starts_with("https://") || url.starts_with("http://") {
        return url.to_string();
    }
    join(endpoint, url)
}

fn join(endpoint: &str, path: &str) -> String {
    format!(
        "{}/{}",
        endpoint.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIKEC4: &str = r#"{
      "$schema": "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
      "skills": [
        {
          "name": "likec4-dsl",
          "type": "archive",
          "description": "Use when working with .c4 files",
          "url": "/.well-known/agent-skills/likec4-dsl.tar.gz",
          "digest": "sha256:bb4c8e439a95f70ced963fe4055446104e76fe13c5d49e3194a4e0f10f380d92"
        }
      ]
    }"#;

    #[test]
    fn reads_the_published_index_shape() {
        let index = parse_index(LIKEC4).unwrap();
        assert!(index.invalid.is_empty());
        let entries = index.entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "likec4-dsl");
        assert_eq!(
            entries[0].url,
            "/.well-known/agent-skills/likec4-dsl.tar.gz"
        );
        assert!(entries[0].digest.starts_with("sha256:"));
    }

    #[test]
    fn builds_index_and_archive_urls() {
        assert_eq!(
            index_url("https://likec4.dev/"),
            "https://likec4.dev/.well-known/agent-skills/index.json"
        );
        assert_eq!(
            archive_url(
                "https://likec4.dev/",
                "/.well-known/agent-skills/likec4-dsl.tar.gz"
            ),
            "https://likec4.dev/.well-known/agent-skills/likec4-dsl.tar.gz"
        );
        assert_eq!(
            archive_url("https://likec4.dev/", "https://cdn.example.test/a.tar.gz"),
            "https://cdn.example.test/a.tar.gz"
        );
    }

    #[test]
    fn skips_entries_that_are_not_archives() {
        let json = r#"{"skills":[{"name":"x","type":"git","url":"https://x/y.git"}]}"#;
        let index = parse_index(json).unwrap();
        assert!(index.entries.is_empty());
        assert!(index.invalid.is_empty());
    }

    /// The name becomes a directory under the extraction root, so a name that
    /// could leave it is reported and never reaches the fetch.
    #[test]
    fn reports_names_that_are_not_skill_names_and_keeps_the_rest() {
        let digest = format!("sha256:{}", "a".repeat(64));
        for hostile in ["../../escaped", "/tmp/planted", "a/b", "Upper", ""] {
            let json = format!(
                r#"{{"skills":[
                    {{"name":{hostile:?},"type":"archive","url":"/x.tar.gz","digest":"{digest}"}},
                    {{"name":"good","type":"archive","url":"/g.tar.gz","digest":"{digest}"}}
                ]}}"#
            );
            let index = parse_index(&json).unwrap();
            let names: Vec<&str> = index.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["good"], "{hostile}");
            assert_eq!(index.invalid.len(), 1, "{hostile}");
            assert_eq!(index.invalid[0].name, hostile);
            assert!(index.invalid[0].reason.contains("not a valid skill name"));
        }
    }

    #[test]
    fn a_name_listed_twice_is_reported_and_not_fetched() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let entry = |name: &str, url: &str| {
            format!(r#"{{"name":"{name}","type":"archive","url":"{url}","digest":"{digest}"}}"#)
        };
        let json = format!(
            r#"{{"skills":[{},{},{}]}}"#,
            entry("dsl", "/one.tar.gz"),
            entry("good", "/g.tar.gz"),
            entry("dsl", "/two.tar.gz")
        );

        let index = parse_index(&json).unwrap();

        let names: Vec<&str> = index.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert_eq!(index.invalid.len(), 1);
        assert_eq!(index.invalid[0].name, "dsl");
        assert_eq!(index.invalid[0].reason, "the index lists `dsl` 2 times");
    }

    #[test]
    fn rejects_entries_without_a_usable_digest() {
        let json =
            r#"{"skills":[{"name":"x","type":"archive","url":"/x.tar.gz","digest":"md5:aa"}]}"#;
        assert!(
            parse_index(json)
                .unwrap_err()
                .to_string()
                .contains("unusable digest")
        );
        let json = r#"{"skills":[{"name":"x","type":"archive","url":"/x.tar.gz"}]}"#;
        assert!(
            parse_index(json)
                .unwrap_err()
                .to_string()
                .contains("no url or digest")
        );
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(
            parse_index("not json")
                .unwrap_err()
                .to_string()
                .contains("malformed")
        );
    }
}
