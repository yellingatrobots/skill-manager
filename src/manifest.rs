//! The manifest at `$XDG_CONFIG_HOME/skill-manager/skills.toml` — the only
//! file a human edits.

use crate::error::{Error, Result};
use crate::lock::SourceKind;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Reserved for the built-in `sm-provenance` skill (ADR-0002).
pub const RESERVED_SOURCE_ID: &str = "sm";
pub const MANIFEST_VERSION: i64 = 1;

/// Written on first run: a valid manifest whose every source is a commented example.
pub const TEMPLATE: &str = r#"version = 1

# Each [sources.<source-id>] table declares one upstream, and the source ID namespaces
# every skill it deploys. Uncomment an example and adjust it, or run
# `skill-manager add <source-id>-<skill>` to select a skill under a source.

# [sources.mp]
# github = "mattpocock/skills"
# ref = "main"
# skills = ["handoff", "tdd"]

# [sources.kepano]
# git = "git@github.com:kepano/obsidian-skills.git"
# dir = "skills"

# [sources.likec4]
# well_known = "https://likec4.dev/"

# [sources.me]
# path = "~/etc/ai/skills"
"#;

/// Writes the template when no manifest exists. Reports whether it wrote one.
pub fn scaffold(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    crate::fsx::write_atomic(path, TEMPLATE.as_bytes())?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Git {
        url: String,
    },
    GitHub {
        repo: String,
    },
    WellKnown {
        endpoint: String,
    },
    Path {
        configured: String,
        resolved: PathBuf,
    },
}

impl Transport {
    pub fn kind(&self) -> &'static str {
        match self {
            Transport::Git { .. } => "git",
            Transport::GitHub { .. } => "github",
            Transport::WellKnown { .. } => "well_known",
            Transport::Path { .. } => "path",
        }
    }

    /// The identity recorded in the lock, or the configured path for local sources.
    pub fn url(&self) -> String {
        match self {
            Transport::Git { url } => url.clone(),
            Transport::GitHub { repo } => format!("https://github.com/{repo}.git"),
            Transport::WellKnown { endpoint } => endpoint.clone(),
            Transport::Path { configured, .. } => configured.clone(),
        }
    }

    /// The kind this transport is locked as; a local path is never locked.
    pub fn lock_kind(&self) -> Option<SourceKind> {
        match self {
            Transport::Git { .. } => Some(SourceKind::Git),
            Transport::GitHub { .. } => Some(SourceKind::GitHub),
            Transport::WellKnown { .. } => Some(SourceKind::WellKnown),
            Transport::Path { .. } => None,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Transport::Path { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub source_id: String,
    pub transport: Transport,
    pub git_ref: Option<String>,
    pub dir: Option<String>,
    /// `None` selects every discovered skill.
    pub skills: Option<Vec<String>>,
}

impl Source {
    pub fn selects(&self, skill: &str) -> bool {
        match &self.skills {
            None => true,
            Some(selected) => selected.iter().any(|name| name == skill),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub sources: BTreeMap<String, Source>,
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawManifest = toml::from_str(text).map_err(|error| invalid(error.message()))?;
        if raw.version != MANIFEST_VERSION {
            return Err(invalid(format!(
                "unsupported manifest version {}; expected {MANIFEST_VERSION}",
                raw.version
            )));
        }

        let mut sources = BTreeMap::new();
        for (source_id, raw_source) in raw.sources {
            let source = build_source(&source_id, raw_source)?;
            sources.insert(source_id, source);
        }
        Ok(Manifest { sources })
    }

    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::io(path, source))?;
        Manifest::parse(&text)
    }

    /// Sources that resolve to an upstream coordinate: `update` fetches them
    /// into the store and records them in the lock.
    pub fn remote(&self) -> impl Iterator<Item = &Source> {
        self.sources
            .values()
            .filter(|source| !source.transport.is_local())
    }

    /// Sources read straight from their working tree when `apply` runs. They
    /// never enter the lock or the store (ADR-0005).
    pub fn local(&self) -> impl Iterator<Item = &Source> {
        self.sources
            .values()
            .filter(|source| source.transport.is_local())
    }

    pub fn is_remote(&self, source_id: &str) -> bool {
        self.sources
            .get(source_id)
            .is_some_and(|source| !source.transport.is_local())
    }

    pub fn source(&self, source_id: &str) -> Result<&Source> {
        self.sources
            .get(source_id)
            .ok_or_else(|| invalid(format!("no source `{source_id}` in the manifest")))
    }
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::Manifest(message.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    version: i64,
    #[serde(default)]
    sources: BTreeMap<String, RawSource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    git: Option<String>,
    github: Option<String>,
    well_known: Option<String>,
    path: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    dir: Option<String>,
    skills: Option<Vec<String>>,
}

fn build_source(source_id: &str, raw: RawSource) -> Result<Source> {
    validate_source_id(source_id)?;

    let declared: Vec<(&str, String)> = [
        ("git", raw.git),
        ("github", raw.github),
        ("well_known", raw.well_known),
        ("path", raw.path),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();

    let transport = match declared.as_slice() {
        [] => {
            return Err(invalid(format!(
                "source `{source_id}` declares no transport; expected one of git, github, well_known, path"
            )));
        }
        [(key, value)] => build_transport(source_id, key, value.clone())?,
        _ => {
            let keys: Vec<&str> = declared.iter().map(|(key, _)| *key).collect();
            return Err(invalid(format!(
                "source `{source_id}` declares more than one transport: {}",
                keys.join(", ")
            )));
        }
    };

    if raw.git_ref.is_some()
        && !matches!(transport, Transport::Git { .. } | Transport::GitHub { .. })
    {
        return Err(invalid(format!(
            "source `{source_id}` sets `ref`, which only applies to git and github sources"
        )));
    }
    if let Some(git_ref) = &raw.git_ref {
        reject_option_shape(source_id, "ref", git_ref)?;
    }
    if raw.dir.is_some() && matches!(transport, Transport::WellKnown { .. }) {
        return Err(invalid(format!(
            "source `{source_id}` sets `dir`, which does not apply to well_known sources"
        )));
    }
    if let Some(dir) = &raw.dir {
        validate_relative_dir(source_id, dir)?;
    }
    if let Some(skills) = &raw.skills {
        validate_skills(source_id, skills)?;
    }

    Ok(Source {
        source_id: source_id.to_string(),
        transport,
        git_ref: raw.git_ref,
        dir: raw.dir,
        skills: raw.skills,
    })
}

fn build_transport(source_id: &str, key: &str, value: String) -> Result<Transport> {
    if value.trim().is_empty() {
        return Err(invalid(format!(
            "source `{source_id}` has an empty `{key}`"
        )));
    }
    match key {
        "git" => {
            reject_option_shape(source_id, key, &value)?;
            Ok(Transport::Git { url: value })
        }
        "github" => {
            validate_github_shorthand(source_id, &value)?;
            Ok(Transport::GitHub {
                repo: value.trim_end_matches('/').to_string(),
            })
        }
        "well_known" => {
            if !value.starts_with("https://") {
                return Err(invalid(format!(
                    "source `{source_id}` has a non-HTTPS `well_known` endpoint: {value}"
                )));
            }
            Ok(Transport::WellKnown { endpoint: value })
        }
        "path" => {
            let resolved = expand_tilde(&value);
            // A relative path would name a different directory per working directory.
            if !resolved.is_absolute() {
                return Err(invalid(format!(
                    "source `{source_id}` has a `path` that is neither absolute nor under `~/`: {value}"
                )));
            }
            Ok(Transport::Path {
                resolved,
                configured: value,
            })
        }
        _ => unreachable!("transport keys are enumerated above"),
    }
}

/// A value handed to `git` as an argument must not read as one of its options.
fn reject_option_shape(source_id: &str, key: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.starts_with('-') {
        return Err(invalid(format!(
            "source `{source_id}` has a `{key}` that is empty or starts with `-`: {value}"
        )));
    }
    Ok(())
}

fn validate_source_id(source_id: &str) -> Result<()> {
    if source_id == RESERVED_SOURCE_ID {
        return Err(invalid(format!(
            "`{RESERVED_SOURCE_ID}` is a reserved source ID"
        )));
    }
    if source_id.is_empty() {
        return Err(invalid("a source ID may not be empty"));
    }
    // No `-`: it separates source_id from skill in a deployed name (ADR-0013).
    let allowed = source_id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !allowed {
        return Err(invalid(format!(
            "source ID `{source_id}` may contain only lowercase letters and digits"
        )));
    }
    Ok(())
}

fn validate_github_shorthand(source_id: &str, value: &str) -> Result<()> {
    let trimmed = value.trim_end_matches('/');
    let shaped = trimmed.split('/').count() == 2
        && trimmed.split('/').all(|part| !part.is_empty())
        && !trimmed.contains(':');
    if !shaped {
        return Err(invalid(format!(
            "source `{source_id}` has a `github` value that is not `owner/repository`: {value}"
        )));
    }
    Ok(())
}

fn validate_relative_dir(source_id: &str, dir: &str) -> Result<()> {
    let path = Path::new(dir);
    if path.is_absolute() || path.components().any(|c| c.as_os_str() == "..") {
        return Err(invalid(format!(
            "source `{source_id}` has a `dir` that is not a relative path inside the source: {dir}"
        )));
    }
    Ok(())
}

fn validate_skills(source_id: &str, skills: &[String]) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for skill in skills {
        if skill.is_empty() {
            return Err(invalid(format!(
                "source `{source_id}` selects an empty skill name"
            )));
        }
        if !crate::skill::is_valid_name(skill) {
            return Err(invalid(format!(
                "source `{source_id}` selects an invalid skill name `{skill}`"
            )));
        }
        if !seen.insert(skill) {
            return Err(invalid(format!(
                "source `{source_id}` selects `{skill}` twice"
            )));
        }
    }
    Ok(())
}

pub fn expand_tilde(path: &str) -> PathBuf {
    let Some(rest) = path.strip_prefix('~') else {
        return PathBuf::from(path);
    };
    let Some(home) = std::env::var_os("HOME") else {
        return PathBuf::from(path);
    };
    match rest.strip_prefix('/') {
        Some(rest) => PathBuf::from(home).join(rest),
        None if rest.is_empty() => PathBuf::from(home),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Manifest {
        Manifest::parse(text).unwrap()
    }

    fn error(text: &str) -> String {
        Manifest::parse(text).unwrap_err().to_string()
    }

    /// `ref` and `git` become arguments to the git client, where a leading
    /// `-` would be read as an option such as `--upload-pack=<command>`.
    #[test]
    fn rejects_a_ref_or_git_url_shaped_like_an_option() {
        let message =
            error("version = 1\n[sources.mp]\ngithub = \"o/r\"\nref = \"--upload-pack=x\"\n");
        assert!(message.contains("`ref`"), "{message}");
        let message = error("version = 1\n[sources.mp]\ngit = \"--upload-pack=x\"\n");
        assert!(message.contains("`git`"), "{message}");
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"o/r\"\nref = \"\"\n").contains("`ref`")
        );
    }

    /// A relative `path` resolved against wherever the command happened to
    /// run, so the same manifest deployed different content per directory.
    #[test]
    fn rejects_a_local_path_that_is_not_absolute_or_under_the_home_directory() {
        for relative in ["skills", "./skills", "../skills", "~other/skills"] {
            let message = error(&format!(
                "version = 1\n[sources.me]\npath = \"{relative}\"\n"
            ));
            assert!(
                message.contains("neither absolute nor under `~/`"),
                "{message}"
            );
        }
        parse("version = 1\n[sources.me]\npath = \"/srv/skills\"\n");
        parse("version = 1\n[sources.me]\npath = \"~/skills\"\n");
        parse("version = 1\n[sources.me]\npath = \"~\"\n");
    }

    #[test]
    fn the_template_parses_as_a_manifest_that_declares_nothing() {
        let manifest = parse(TEMPLATE);
        assert!(manifest.sources.is_empty());
    }

    #[test]
    fn scaffolding_writes_the_template_only_when_the_manifest_is_absent() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("skill-manager/skills.toml");

        assert!(scaffold(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);

        std::fs::write(&path, "version = 1\n").unwrap();
        assert!(!scaffold(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "version = 1\n");
    }

    #[test]
    fn reads_every_transport() {
        let manifest = parse(
            r#"
            version = 1
            [sources.mp]
            github = "mattpocock/skills"
            ref = "main"
            skills = ["handoff", "tdd"]

            [sources.kepano]
            git = "git@github.com:kepano/obsidian-skills.git"
            dir = "skills"

            [sources.likec4]
            well_known = "https://likec4.dev/"

            [sources.me]
            path = "~/etc/ai/skills"
            "#,
        );

        let mp = &manifest.sources["mp"];
        assert_eq!(
            mp.transport,
            Transport::GitHub {
                repo: "mattpocock/skills".into()
            }
        );
        assert_eq!(
            mp.transport.url(),
            "https://github.com/mattpocock/skills.git"
        );
        assert_eq!(mp.git_ref.as_deref(), Some("main"));
        assert_eq!(
            mp.skills.as_deref(),
            Some(["handoff".to_string(), "tdd".to_string()].as_slice())
        );

        assert_eq!(manifest.sources["kepano"].dir.as_deref(), Some("skills"));
        assert_eq!(manifest.sources["likec4"].transport.kind(), "well_known");
        for source in manifest.sources.values() {
            let locked_as = source.transport.lock_kind().map(SourceKind::as_str);
            let expected = (!source.transport.is_local()).then(|| source.transport.kind());
            assert_eq!(locked_as, expected);
        }
        assert!(manifest.sources["me"].transport.is_local());
        assert!(manifest.sources["me"].selects("anything"));
    }

    #[test]
    fn sources_partition_into_local_and_remote() {
        let manifest = parse(
            "version = 1\n\
             [sources.mp]\ngithub = \"a/b\"\n\
             [sources.kepano]\ngit = \"https://x/y.git\"\n\
             [sources.likec4]\nwell_known = \"https://likec4.dev/\"\n\
             [sources.me]\npath = \"/x\"\n",
        );

        let ids = |sources: Vec<&Source>| -> Vec<String> {
            sources.into_iter().map(|s| s.source_id.clone()).collect()
        };

        assert_eq!(ids(manifest.remote().collect()), ["kepano", "likec4", "mp"]);
        assert_eq!(ids(manifest.local().collect()), ["me"]);
        assert!(manifest.is_remote("mp"));
        assert!(!manifest.is_remote("me"));
        assert!(!manifest.is_remote("absent"));
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\nbranch = \"main\"\n")
                .contains("branch")
        );
    }

    #[test]
    fn rejects_unsupported_versions() {
        assert!(error("version = 2\n").contains("version 2"));
    }

    #[test]
    fn rejects_the_reserved_source_id() {
        assert!(error("version = 1\n[sources.sm]\ngithub = \"a/b\"\n").contains("reserved"));
    }

    #[test]
    fn rejects_source_ids_that_would_make_a_deployed_name_ambiguous() {
        assert!(
            error("version = 1\n[sources.my-skills]\ngithub = \"a/b\"\n")
                .contains("lowercase letters and digits")
        );
        assert!(
            error("version = 1\n[sources.MP]\ngithub = \"a/b\"\n")
                .contains("lowercase letters and digits")
        );
    }

    #[test]
    fn requires_exactly_one_transport() {
        assert!(error("version = 1\n[sources.mp]\nref = \"main\"\n").contains("no transport"));
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\ngit = \"https://x/y.git\"\n")
                .contains("more than one transport")
        );
    }

    #[test]
    fn restricts_ref_and_dir_to_the_transports_that_support_them() {
        assert!(
            error("version = 1\n[sources.me]\npath = \"/x\"\nref = \"main\"\n").contains("`ref`")
        );
        assert!(
            error("version = 1\n[sources.l]\nwell_known = \"https://x/\"\ndir = \"skills\"\n")
                .contains("`dir`")
        );
    }

    #[test]
    fn rejects_dir_escaping_the_source() {
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\ndir = \"../x\"\n")
                .contains("relative")
        );
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\ndir = \"/x\"\n")
                .contains("relative")
        );
    }

    #[test]
    fn rejects_malformed_github_shorthand() {
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"mattpocock\"\n")
                .contains("owner/repository")
        );
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"git@github.com:a/b.git\"\n")
                .contains("owner/repository")
        );
    }

    #[test]
    fn rejects_non_https_well_known_endpoints() {
        assert!(error("version = 1\n[sources.l]\nwell_known = \"http://x/\"\n").contains("HTTPS"));
    }

    #[test]
    fn rejects_invalid_skill_selections() {
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\nskills = [\"mp:handoff\"]\n")
                .contains("invalid skill name")
        );
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\nskills = [\"Handoff\"]\n")
                .contains("invalid skill name")
        );
        assert!(
            error("version = 1\n[sources.mp]\ngithub = \"a/b\"\nskills = [\"x\", \"x\"]\n")
                .contains("twice")
        );
    }

    #[test]
    fn selects_only_listed_skills_when_skills_is_present() {
        let manifest =
            parse("version = 1\n[sources.mp]\ngithub = \"a/b\"\nskills = [\"handoff\"]\n");
        assert!(manifest.sources["mp"].selects("handoff"));
        assert!(!manifest.sources["mp"].selects("tdd"));
    }
}
