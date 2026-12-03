//! The lock at `$XDG_CONFIG_HOME/skill-manager/skills.lock` — the record of
//! resolution (ADR-0007).

use crate::change::Change;
use crate::error::{Error, IoContext, Result};
use crate::fsx;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const LOCK_VERSION: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedSkill {
    /// Where the skill sat inside its source, for provenance.
    pub path: String,
    /// The frontmatter `name:` that namespacing overwrote.
    pub upstream_name: String,
    /// What identifies the content at its origin: a commit SHA, an archive digest.
    pub coordinate: String,
    /// The content digest of what was extracted into the store.
    pub digest: String,
}

/// The transports that resolve to a lock entry. A local path has none: it is
/// read from its working tree (ADR-0005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum SourceKind {
    #[serde(rename = "git")]
    Git,
    #[serde(rename = "github")]
    GitHub,
    #[serde(rename = "well_known")]
    WellKnown,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Git => "git",
            SourceKind::GitHub => "github",
            SourceKind::WellKnown => "well_known",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedSource {
    pub kind: SourceKind,
    pub url: String,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub dir: Option<String>,
    #[serde(default)]
    pub skills: BTreeMap<String, LockedSkill>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lock {
    pub sources: BTreeMap<String, LockedSource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLock {
    version: i64,
    #[serde(default)]
    sources: BTreeMap<String, LockedSource>,
}

impl Lock {
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawLock =
            toml::from_str(text).map_err(|error| Error::Lock(error.message().to_string()))?;
        if raw.version != LOCK_VERSION {
            return Err(Error::Lock(format!(
                "unsupported lock version {}; expected {LOCK_VERSION}",
                raw.version
            )));
        }
        Ok(Lock {
            sources: raw.sources,
        })
    }

    /// An absent lock file is an empty lock; a malformed one is an error.
    pub fn read(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Lock::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Lock::default()),
            Err(error) => Err(Error::io(path, error)),
        }
    }

    /// Returns the file written, with any symlink chain followed.
    pub fn write(&self, path: &Path) -> Result<std::path::PathBuf> {
        let rendered = self.render();
        // Read back before it replaces the old one: a lock that cannot be
        // parsed would stop every later command.
        assert_eq!(
            Lock::parse(&rendered).ok().as_ref(),
            Some(self),
            "a rendered lock reads back as itself"
        );
        fsx::write_atomic(path, rendered.as_bytes())
    }

    pub fn render(&self) -> String {
        let mut out = format!("version = {LOCK_VERSION}\n");
        for (source_id, source) in &self.sources {
            out.push_str(&format!("\n[sources.{}]\n", key(source_id)));
            out.push_str(&entry("kind", source.kind.as_str()));
            out.push_str(&entry("url", &source.url));
            if let Some(git_ref) = &source.git_ref {
                out.push_str(&entry("ref", git_ref));
            }
            if let Some(dir) = &source.dir {
                out.push_str(&entry("dir", dir));
            }
            for (name, skill) in &source.skills {
                out.push_str(&format!(
                    "\n[sources.{}.skills.{}]\n",
                    key(source_id),
                    key(name)
                ));
                out.push_str(&entry("path", &skill.path));
                out.push_str(&entry("upstream_name", &skill.upstream_name));
                out.push_str(&entry("coordinate", &skill.coordinate));
                out.push_str(&entry("digest", &skill.digest));
            }
        }
        out
    }

    pub fn skill(&self, source_id: &str, skill: &str) -> Option<&LockedSkill> {
        self.sources.get(source_id)?.skills.get(skill)
    }
}

fn entry(key: &str, value: &str) -> String {
    format!("{key} = {}\n", string(value))
}

/// A TOML basic string. Every control character is escaped: TOML forbids them
/// raw, and these values come from upstream frontmatter and index files.
fn string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// TOML bare keys are unquoted; anything else is quoted.
fn key(value: &str) -> String {
    let bare = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if bare {
        value.to_string()
    } else {
        string(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDiff {
    pub source_id: String,
    pub skills: BTreeMap<String, Change<LockedSkill>>,
}

impl SourceDiff {
    pub fn changed(&self) -> bool {
        self.skills.values().any(Change::is_change)
    }
}

/// Every source and skill in either lock, ordered by source ID.
pub fn diff(before: &Lock, after: &Lock) -> Vec<SourceDiff> {
    let empty = BTreeMap::new();
    let skills_of = |lock: &Lock, source_id: &str| {
        lock.sources
            .get(source_id)
            .map(|source| &source.skills)
            .unwrap_or(&empty)
            .clone()
    };
    let source_ids: std::collections::BTreeSet<&String> =
        before.sources.keys().chain(after.sources.keys()).collect();
    source_ids
        .into_iter()
        .map(|source_id| {
            let old = skills_of(before, source_id);
            let mut new = skills_of(after, source_id);
            let mut skills = BTreeMap::new();
            for (name, was) in old {
                let change = match new.remove(&name) {
                    None => Change::Removed(was),
                    Some(now) if now == was => Change::Unchanged(now),
                    Some(now) => Change::Changed(was, now),
                };
                skills.insert(name, change);
            }
            for (name, now) in new {
                skills.insert(name, Change::Added(now));
            }
            SourceDiff {
                source_id: source_id.clone(),
                skills,
            }
        })
        .collect()
}

/// Reads a lock, or fails with the actionable message the commands share.
pub fn read_required(path: &Path) -> Result<Lock> {
    if !path.exists() {
        return Err(Error::Lock(format!(
            "{} does not exist; run `skill-manager update` to create it",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path).at(path)?;
    Lock::parse(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(digest: &str) -> LockedSkill {
        LockedSkill {
            path: "skills/handoff".into(),
            upstream_name: "handoff".into(),
            coordinate: "git:abc123".into(),
            digest: digest.into(),
        }
    }

    fn sample() -> Lock {
        let mut skills = BTreeMap::new();
        skills.insert("handoff".to_string(), skill("sha256:aa"));
        let mut sources = BTreeMap::new();
        sources.insert(
            "mp".to_string(),
            LockedSource {
                kind: SourceKind::GitHub,
                url: "https://github.com/mattpocock/skills.git".into(),
                git_ref: Some("main".into()),
                dir: None,
                skills,
            },
        );
        Lock { sources }
    }

    #[test]
    fn renders_the_documented_shape() {
        assert_eq!(
            sample().render(),
            "version = 1\n\
             \n[sources.mp]\n\
             kind = \"github\"\n\
             url = \"https://github.com/mattpocock/skills.git\"\n\
             ref = \"main\"\n\
             \n[sources.mp.skills.handoff]\n\
             path = \"skills/handoff\"\n\
             upstream_name = \"handoff\"\n\
             coordinate = \"git:abc123\"\n\
             digest = \"sha256:aa\"\n"
        );
    }

    #[test]
    fn round_trips_through_toml() {
        let lock = sample();
        assert_eq!(Lock::parse(&lock.render()).unwrap(), lock);
    }

    #[test]
    fn quotes_keys_that_are_not_bare() {
        let mut lock = Lock::default();
        let mut source = sample().sources["mp"].clone();
        let entry = source.skills.remove("handoff").unwrap();
        source.skills.insert("hand.off".into(), entry);
        lock.sources.insert("mp".into(), source);
        assert!(lock.render().contains("[sources.mp.skills.\"hand.off\"]"));
        assert_eq!(Lock::parse(&lock.render()).unwrap(), lock);
    }

    /// Values come from upstream files, so any character may appear; a lock
    /// this tool wrote must always be one it can read back.
    #[test]
    fn control_characters_in_values_round_trip() {
        let mut lock = sample();
        let entry = lock
            .sources
            .get_mut("mp")
            .unwrap()
            .skills
            .get_mut("handoff")
            .unwrap();
        entry.upstream_name = "hand\u{1b}off\u{0}\u{8}\u{7f}\u{85} \"q\" \\ \n\t\r é".into();
        entry.path = "a\u{1f}b".into();

        let rendered = lock.render();

        assert!(rendered.contains("hand\\u001Boff\\u0000\\u0008\\u007F\\u0085"));
        assert_eq!(Lock::parse(&rendered).unwrap(), lock);
    }

    /// The kind decides how `hydrate` fetches; anything unknown, a local
    /// `path` included, used to be fetched as if it were git.
    #[test]
    fn reads_the_three_remote_kinds_and_rejects_any_other() {
        for (text, kind) in [
            ("git", SourceKind::Git),
            ("github", SourceKind::GitHub),
            ("well_known", SourceKind::WellKnown),
        ] {
            let lock = Lock::parse(&format!(
                "version = 1\n[sources.mp]\nkind = \"{text}\"\nurl = \"u\"\n"
            ))
            .unwrap();
            assert_eq!(lock.sources["mp"].kind, kind);
            assert_eq!(kind.as_str(), text);
        }
        for unknown in ["path", "svn", "GitHub", ""] {
            let error = Lock::parse(&format!(
                "version = 1\n[sources.mp]\nkind = \"{unknown}\"\nurl = \"u\"\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains("unknown variant"), "{error}");
        }
    }

    #[test]
    fn rejects_unsupported_versions_and_unknown_keys() {
        assert!(Lock::parse("version = 2\n").is_err());
        assert!(
            Lock::parse("version = 1\n[sources.mp]\nkind = \"git\"\nurl = \"u\"\nnope = 1\n")
                .is_err()
        );
    }

    #[test]
    fn a_missing_lock_file_reads_as_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(
            Lock::read(&dir.path().join("skills.lock")).unwrap(),
            Lock::default()
        );
    }

    fn with(entries: &[(&str, &str, LockedSkill)]) -> Lock {
        let mut lock = Lock::default();
        for (source_id, name, skill) in entries {
            lock.sources
                .entry(source_id.to_string())
                .or_insert_with(|| LockedSource {
                    skills: BTreeMap::new(),
                    ..sample().sources["mp"].clone()
                })
                .skills
                .insert(name.to_string(), skill.clone());
        }
        lock
    }

    #[test]
    fn diff_classifies_every_skill_in_either_lock() {
        let before = with(&[
            ("mp", "kept", skill("sha256:aa")),
            ("mp", "moved", skill("sha256:aa")),
            ("mp", "gone", skill("sha256:aa")),
            ("old", "x", skill("sha256:aa")),
        ]);
        let after = with(&[
            ("mp", "kept", skill("sha256:aa")),
            ("mp", "moved", skill("sha256:bb")),
            ("mp", "new", skill("sha256:cc")),
            ("fresh", "y", skill("sha256:dd")),
        ]);
        let diff = diff(&before, &after);
        let ids: Vec<&str> = diff.iter().map(|s| s.source_id.as_str()).collect();
        assert_eq!(ids, ["fresh", "mp", "old"]);
        let mp = &diff[1].skills;
        assert_eq!(mp["kept"], Change::Unchanged(skill("sha256:aa")));
        assert_eq!(
            mp["moved"],
            Change::Changed(skill("sha256:aa"), skill("sha256:bb"))
        );
        assert_eq!(mp["gone"], Change::Removed(skill("sha256:aa")));
        assert_eq!(mp["new"], Change::Added(skill("sha256:cc")));
        assert_eq!(diff[0].skills["y"], Change::Added(skill("sha256:dd")));
        assert_eq!(diff[2].skills["x"], Change::Removed(skill("sha256:aa")));
    }

    #[test]
    fn read_required_points_at_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let error = read_required(&dir.path().join("skills.lock"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("skill-manager update"));
    }

    mod properties {
        use super::*;
        use crate::commands::testing::any_text;
        use proptest::prelude::*;

        fn locked_skill() -> impl Strategy<Value = LockedSkill> {
            (any_text(), any_text(), any_text(), any_text()).prop_map(
                |(path, upstream_name, coordinate, digest)| LockedSkill {
                    path,
                    upstream_name,
                    coordinate,
                    digest,
                },
            )
        }

        fn locked_source() -> impl Strategy<Value = LockedSource> {
            (
                proptest::sample::select(vec![
                    SourceKind::Git,
                    SourceKind::GitHub,
                    SourceKind::WellKnown,
                ]),
                any_text(),
                proptest::option::of(any_text()),
                proptest::option::of(any_text()),
                proptest::collection::btree_map(any_text(), locked_skill(), 0..4),
            )
                .prop_map(|(kind, url, git_ref, dir, skills)| LockedSource {
                    kind,
                    url,
                    git_ref,
                    dir,
                    skills,
                })
        }

        proptest! {
            /// Goal: a lock this tool writes is always one it can read.
            /// Method: round trip. Every key and value is arbitrary text,
            /// because they are copied from upstream files; the oracle is the
            /// `toml` parser, which shares no code with the renderer.
            #[test]
            fn any_lock_reads_back_as_it_was_written(
                sources in proptest::collection::btree_map(any_text(), locked_source(), 0..4),
            ) {
                let lock = Lock { sources };
                let reread = Lock::parse(&lock.render());
                prop_assert_eq!(reread.ok(), Some(lock));
            }
        }
    }
}
