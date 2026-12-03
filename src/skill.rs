//! Discovery: a skill is any directory containing `SKILL.md` (ADR-0016).

use crate::error::{IoContext, Result};
use crate::frontmatter::SkillDoc;
use crate::tree::Tree;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const SKILL_FILE: &str = "SKILL.md";

/// The shape the agent-skills spec allows for a `name:`, which a deployed
/// `<source-id>-<skill>` must still satisfy: `^[a-z0-9]+(-[a-z0-9]+)*$`.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// A structurally valid skill found in a source.
#[derive(Debug, Clone)]
pub struct Skill {
    /// The directory name, or the repository name for a skill at a git source's
    /// root — the `<skill>` half of `<source-id>-<skill>`.
    pub name: String,
    /// The frontmatter `name:` that namespacing will overwrite.
    pub upstream_name: String,
    pub doc: SkillDoc,
    pub tree: Tree,
}

/// Provenance is injected into `metadata`, so that key must be a map we can
/// extend, and it must not already claim one of our keys (ADR-0013, ADR-0015).
pub fn check_injectable(doc: &SkillDoc) -> std::result::Result<(), String> {
    let metadata = crate::generate::METADATA;
    if !doc.frontmatter.is_extensible_map(metadata) {
        return Err(format!(
            "frontmatter `{metadata}` is not a map, so provenance cannot be added"
        ));
    }
    for key in crate::generate::INJECTED_KEYS {
        if doc.frontmatter.has_in(metadata, key) {
            return Err(format!(
                "frontmatter `{metadata}` already defines `{key}`, which skill-manager injects"
            ));
        }
    }
    Ok(())
}

/// Where a skill sits inside its source, for provenance.
pub fn relative_path(root: &Path, skill: &Skill) -> String {
    skill
        .tree
        .root()
        .strip_prefix(root)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| skill.name.clone())
}

#[derive(Debug, Clone)]
pub struct InvalidSkill {
    pub name: String,
    pub reason: String,
}

/// Everything one source walk found, valid and invalid.
#[derive(Debug, Default)]
pub struct Discovery {
    pub skills: Vec<Skill>,
    pub invalid: Vec<InvalidSkill>,
}

impl Discovery {
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    #[cfg(test)]
    pub fn names(&self) -> Vec<String> {
        self.skills.iter().map(|skill| skill.name.clone()).collect()
    }
}

/// Walks `root`, narrowed by an optional relative `dir`, for skill directories.
pub fn discover(root: &Path, dir: Option<&str>) -> Result<Discovery> {
    discover_from(root, dir, None)
}

/// As `discover`, for a root whose directory name is an accident of where the
/// source was fetched to: a skill at the root itself is named `root_name`.
pub fn discover_named(root: &Path, dir: Option<&str>, root_name: &str) -> Result<Discovery> {
    discover_from(root, dir, Some(root_name))
}

fn discover_from(root: &Path, dir: Option<&str>, root_name: Option<&str>) -> Result<Discovery> {
    let starts_at_root = dir.is_none_or(|relative| {
        Path::new(relative)
            .components()
            .all(|component| component == Component::CurDir)
    });
    let start = match dir {
        Some(relative) => root.join(relative),
        None => root.to_path_buf(),
    };
    let mut discovery = Discovery::default();
    if !start.is_dir() {
        return Err(crate::error::Error::io(
            &start,
            std::io::Error::new(std::io::ErrorKind::NotFound, "source directory not found"),
        ));
    }
    let mut locations = Vec::new();
    if start.join(SKILL_FILE).is_file() {
        let name = match root_name {
            Some(root_name) if starts_at_root => root_name.to_string(),
            _ => directory_name(&start),
        };
        collect_skill(&start, name, &mut discovery, &mut locations);
    } else {
        walk(&start, &mut discovery, &mut locations)?;
    }
    reject_duplicate_names(&start, &mut discovery, &locations);
    discovery.skills.sort_by(|a, b| a.name.cmp(&b.name));
    discovery.invalid.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(
        discovery
            .skills
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name),
        "a discovered skill name is unique within its source"
    );
    assert!(
        discovery
            .skills
            .iter()
            .all(|skill| is_valid_name(&skill.name)),
        "a discovered skill has the skill-name shape"
    );
    Ok(discovery)
}

/// A skill's identity is its directory name, so two directories with one name
/// are one identity with two contents: neither is deployed.
fn reject_duplicate_names(
    start: &Path,
    discovery: &mut Discovery,
    locations: &[(String, PathBuf)],
) {
    let mut by_name: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, path) in locations {
        let shown = path.strip_prefix(start).unwrap_or(path);
        by_name
            .entry(name)
            .or_default()
            .push(shown.display().to_string());
    }
    for (name, mut paths) in by_name {
        if paths.len() < 2 {
            continue;
        }
        paths.sort();
        discovery.skills.retain(|skill| skill.name != name);
        discovery.invalid.retain(|invalid| invalid.name != name);
        discovery.invalid.push(InvalidSkill {
            name: name.to_string(),
            reason: format!(
                "more than one directory is named `{name}`: {}",
                paths.join(", ")
            ),
        });
    }
}

fn walk(
    dir: &Path,
    discovery: &mut Discovery,
    locations: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dir).at(dir)? {
        let entry = entry.at(dir)?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).at(&path)?;
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if !metadata.is_dir() || hidden {
            continue;
        }
        children.push(path);
    }

    for child in children {
        if child.join(SKILL_FILE).is_file() {
            collect_skill(&child, directory_name(&child), discovery, locations);
        } else {
            walk(&child, discovery, locations)?;
        }
    }
    Ok(())
}

fn directory_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn collect_skill(
    path: &Path,
    name: String,
    discovery: &mut Discovery,
    locations: &mut Vec<(String, PathBuf)>,
) {
    locations.push((name.clone(), path.to_path_buf()));

    match read_skill(&name, path) {
        Ok(skill) => discovery.skills.push(skill),
        Err(reason) => discovery.invalid.push(InvalidSkill { name, reason }),
    }
}

fn read_skill(name: &str, path: &Path) -> std::result::Result<Skill, String> {
    if !is_valid_name(name) {
        return Err(format!(
            "`{name}` is not a valid skill name: lowercase letters and digits, separated by single `-`"
        ));
    }
    let tree = Tree::read(path).map_err(|error| error.to_string())?;
    let source = tree
        .read_file(SKILL_FILE)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{SKILL_FILE} is not a regular file"))?;
    let text = String::from_utf8(source).map_err(|_| format!("{SKILL_FILE} is not valid UTF-8"))?;
    let doc = SkillDoc::parse(&text).map_err(|error| error.to_string())?;
    check_injectable(&doc)?;

    Ok(Skill {
        name: name.to_string(),
        upstream_name: doc.name().to_string(),
        doc,
        tree,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn skill_md(name: &str) -> String {
        format!("---\nname: {name}\ndescription: does {name}\n---\nbody\n")
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn finds_nested_skill_directories() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "skills/handoff/SKILL.md", &skill_md("handoff"));
        write(dir.path(), "skills/tdd/SKILL.md", &skill_md("tdd"));
        write(dir.path(), "README.md", "ignored");

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["handoff", "tdd"]);
        assert!(found.invalid.is_empty());
    }

    /// Both directories would deploy to `<source-id>-tdd`, so the name is
    /// reported once and neither is offered, valid or not.
    #[test]
    fn directories_sharing_a_name_are_reported_and_neither_is_a_skill() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "a/tdd/SKILL.md", &skill_md("tdd"));
        write(dir.path(), "b/tdd/SKILL.md", &skill_md("tdd"));
        write(dir.path(), "c/dup/SKILL.md", &skill_md("dup"));
        write(dir.path(), "d/dup/SKILL.md", "no frontmatter");
        write(dir.path(), "a/handoff/SKILL.md", &skill_md("handoff"));

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["handoff"]);
        let invalid: Vec<(&str, &str)> = found
            .invalid
            .iter()
            .map(|skill| (skill.name.as_str(), skill.reason.as_str()))
            .collect();
        assert_eq!(
            invalid,
            [
                (
                    "dup",
                    "more than one directory is named `dup`: c/dup, d/dup"
                ),
                (
                    "tdd",
                    "more than one directory is named `tdd`: a/tdd, b/tdd"
                ),
            ]
        );
    }

    #[test]
    fn narrows_the_walk_to_dir() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "skills/handoff/SKILL.md", &skill_md("handoff"));
        write(dir.path(), "examples/demo/SKILL.md", &skill_md("demo"));

        let found = discover(dir.path(), Some("skills")).unwrap();

        assert_eq!(found.names(), ["handoff"]);
    }

    #[test]
    fn treats_a_root_holding_skill_md_as_one_skill() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("handoff");
        write(&root, "SKILL.md", &skill_md("upstream-handoff"));

        let found = discover(&root, None).unwrap();

        assert_eq!(found.names(), ["handoff"]);
        assert_eq!(found.skills[0].upstream_name, "upstream-handoff");
    }

    /// A fetched source sits in a temporary directory, so a skill at its root
    /// takes the name the caller supplies; skills below the root, and a root
    /// reached through `dir`, keep their directory names.
    #[test]
    fn a_skill_at_a_named_root_takes_the_supplied_name() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("checkout");
        write(&root, "SKILL.md", &skill_md("upstream"));

        for same_root in [None, Some("."), Some("")] {
            let found = discover_named(&root, same_root, "solo").unwrap();
            assert_eq!(found.names(), ["solo"], "{same_root:?}");
            assert_eq!(relative_path(&root, &found.skills[0]), "");
        }

        let nested = dir.path().join("nested");
        write(&nested, "skills/handoff/SKILL.md", &skill_md("handoff"));
        write(&nested, "one/SKILL.md", &skill_md("one"));
        assert_eq!(
            discover_named(&nested, Some("skills"), "repo")
                .unwrap()
                .names(),
            ["handoff"]
        );
        assert_eq!(
            discover_named(&nested, Some("one"), "repo")
                .unwrap()
                .names(),
            ["one"]
        );
    }

    #[test]
    fn a_supplied_root_name_outside_the_spec_shape_is_reported() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "SKILL.md", &skill_md("upstream"));

        let found = discover_named(dir.path(), None, "My_Skill").unwrap();

        assert!(found.skills.is_empty());
        assert_eq!(found.invalid[0].name, "My_Skill");
        assert!(found.invalid[0].reason.contains("valid skill name"));
    }

    #[test]
    fn does_not_recurse_inside_a_skill() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "handoff/SKILL.md", &skill_md("handoff"));
        write(dir.path(), "handoff/nested/SKILL.md", &skill_md("nested"));

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["handoff"]);
    }

    #[test]
    fn skips_hidden_directories() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".git/modules/x/SKILL.md", &skill_md("x"));
        write(dir.path(), "handoff/SKILL.md", &skill_md("handoff"));

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["handoff"]);
    }

    #[test]
    fn reports_skills_with_unusable_skill_md_without_dropping_valid_ones() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "good/SKILL.md", &skill_md("good"));
        write(dir.path(), "bad/SKILL.md", "no frontmatter here\n");

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["good"]);
        assert_eq!(found.invalid.len(), 1);
        assert_eq!(found.invalid[0].name, "bad");
    }

    #[test]
    fn rejects_directory_names_outside_the_spec_shape() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "mp:handoff/SKILL.md", &skill_md("handoff"));
        write(dir.path(), "Hand_off/SKILL.md", &skill_md("handoff"));
        write(dir.path(), "hand--off/SKILL.md", &skill_md("handoff"));

        let found = discover(dir.path(), None).unwrap();

        assert!(found.skills.is_empty());
        assert_eq!(found.invalid.len(), 3);
        assert!(found.invalid[0].reason.contains("valid skill name"));
    }

    #[test]
    fn accepts_hyphenated_lowercase_names() {
        assert!(is_valid_name("tdd"));
        assert!(is_valid_name("likec4-dsl"));
        assert!(!is_valid_name("-tdd"));
        assert!(!is_valid_name("mp:tdd"));
        assert!(!is_valid_name(""));
    }

    #[test]
    fn rejects_a_metadata_block_that_cannot_take_injected_keys() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "nested/SKILL.md",
            "---\nname: nested\ndescription: d\nmetadata:\n  - a\n---\nbody\n",
        );

        let found = discover(dir.path(), None).unwrap();

        assert!(found.skills.is_empty());
        assert!(found.invalid[0].reason.contains("not a map"));
    }

    #[test]
    fn rejects_an_inline_metadata_map_that_already_claims_an_injected_key() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "claimed/SKILL.md",
            "---\nname: claimed\ndescription: d\nmetadata: {\"sm-digest\": {\"x\": 1}}\n---\nbody\n",
        );

        let found = discover(dir.path(), None).unwrap();

        assert!(found.skills.is_empty());
        assert!(found.invalid[0].reason.contains("sm-digest"));
    }

    #[test]
    fn rejects_a_skill_that_already_claims_an_injected_key() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "claimed/SKILL.md",
            "---\nname: claimed\ndescription: d\nmetadata:\n  sm-source-id: theirs\n---\nbody\n",
        );

        let found = discover(dir.path(), None).unwrap();

        assert!(found.skills.is_empty());
        assert!(found.invalid[0].reason.contains("sm-source-id"));
    }

    #[test]
    fn keeps_a_metadata_block_that_uses_other_sm_keys() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "tagged/SKILL.md",
            "---\nname: tagged\ndescription: d\nmetadata:\n  sm-tags: rust\n---\nbody\n",
        );

        let found = discover(dir.path(), None).unwrap();

        assert_eq!(found.names(), ["tagged"]);
    }

    #[test]
    fn rejects_skills_containing_irregular_entries() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "handoff/SKILL.md", &skill_md("handoff"));
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("handoff/link")).unwrap();

        let found = discover(dir.path(), None).unwrap();

        assert!(found.skills.is_empty());
        assert_eq!(found.invalid[0].name, "handoff");
    }

    #[test]
    fn errors_when_the_source_directory_is_missing() {
        let dir = TempDir::new().unwrap();
        assert!(discover(dir.path(), Some("nope")).is_err());
    }
}
