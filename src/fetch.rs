//! Bringing upstream content onto disk. One adapter per transport (ADR-0011).

use crate::archive;
use crate::error::{Error, IoContext, Result};
use crate::git;
use crate::http;
use crate::manifest::{Source, Transport};
use crate::tree;
use crate::wellknown::{self, Index};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A git or github source on disk, at one commit.
#[derive(Debug)]
pub struct Checkout {
    pub root: PathBuf,
    pub coordinate: String,
    _temp: TempDir,
}

/// One archive skill on disk, unwrapped so its directory is named for the index.
#[derive(Debug)]
pub struct ArchiveSkill {
    /// The parent to walk: it contains exactly the index name.
    pub root: PathBuf,
    pub coordinate: String,
    /// The archive path recorded in the lock, so `hydrate` can refetch it.
    pub url_path: String,
    _temp: TempDir,
}

pub fn git_coordinate(commit: &str) -> String {
    format!("git:{commit}")
}

pub fn commit_of(coordinate: &str) -> Option<&str> {
    coordinate.strip_prefix("git:")
}

/// A coordinate cut to twelve characters after its prefix, for listings.
pub fn short_coordinate(coordinate: &str) -> String {
    match coordinate.split_once(':') {
        Some((prefix, rest)) => {
            let head: String = rest.chars().take(12).collect();
            format!("{prefix}:{head}")
        }
        None => coordinate.to_string(),
    }
}

/// A full object name, as `git rev-parse` prints it: SHA-1 or SHA-256 in hex.
pub fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// What a repository is called: the last segment of its URL, without `.git`.
/// Names a skill that sits at the repository root (ADR-0016).
pub fn repository_name(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

/// Checks out `git_ref`, or the source's declared intent when `None`.
pub fn checkout(source: &Source, git_ref: Option<&str>) -> Result<Checkout> {
    let url = match &source.transport {
        Transport::Git { .. } | Transport::GitHub { .. } => source.transport.url(),
        other => {
            return Err(Error::Configuration(format!(
                "source `{}` is a {} source and cannot be checked out",
                source.source_id,
                other.kind()
            )));
        }
    };
    let temp = TempDir::new().at(std::env::temp_dir())?;
    let root = temp.path().join("checkout");
    let wanted = git_ref.or(source.git_ref.as_deref());
    let commit = git::fetch_into(&url, wanted, &root)?;
    Ok(Checkout {
        root,
        coordinate: git_coordinate(&commit),
        _temp: temp,
    })
}

pub fn well_known_index(endpoint: &str) -> Result<Index> {
    wellknown::parse_index(&http::get_string(&wellknown::index_url(endpoint))?)
}

/// Downloads and extracts one archive, verifying its digest when one is expected.
pub fn archive_skill(
    endpoint: &str,
    name: &str,
    url_path: &str,
    expected_digest: Option<&str>,
) -> Result<ArchiveSkill> {
    let url = wellknown::archive_url(endpoint, url_path);
    let bytes = http::get(&url)?;
    let digest = tree::sha256(&bytes).to_string();
    if let Some(expected) = expected_digest
        && digest != expected
    {
        return Err(Error::Network(format!(
            "{url}: archive digest {digest} does not match the locked {expected}"
        )));
    }

    let temp = TempDir::new().at(std::env::temp_dir())?;
    let root = temp.path().join("source");
    install_archive(&bytes, name, &root)?;
    Ok(ArchiveSkill {
        root,
        coordinate: digest,
        url_path: url_path.to_string(),
        _temp: temp,
    })
}

/// Extracts an archive so that `root/<name>` is the skill directory.
pub fn install_archive(bytes: &[u8], name: &str, root: &Path) -> Result<()> {
    assert!(
        crate::skill::is_valid_name(name),
        "archive names are validated where the index and the lock are read"
    );
    let raw = root.join(".extracted");
    archive::extract_tar_gz(bytes, &raw)?;
    let skill_root = archive::skill_root(&raw)?;
    let destination = root.join(name);
    if skill_root == raw {
        // The archive is the skill itself; give it the name the index published.
        fs::create_dir_all(&destination).at(&destination)?;
        for entry in fs::read_dir(&raw).at(&raw)? {
            let path = entry.at(&raw)?.path();
            let target = destination.join(crate::deploy::file_name(&path));
            fs::rename(&path, &target).at(&target)?;
        }
        fs::remove_dir(&raw).at(&raw)?;
    } else {
        fs::rename(&skill_root, &destination).at(&destination)?;
        crate::fsx::remove_tree(&raw)?;
    }
    assert!(destination.is_dir(), "the skill sits under its index name");
    assert!(!raw.exists(), "nothing but the skill is left to walk");
    Ok(())
}

/// A local source is read straight from its working tree (ADR-0005).
///
/// `None` when the configured path is absent: one manifest is shared across
/// machines, and a local directory need not exist on all of them. A path that
/// exists but is not a directory stays an error — that is a manifest mistake.
pub fn local_root(source: &Source) -> Result<Option<PathBuf>> {
    let Transport::Path {
        resolved,
        configured,
    } = &source.transport
    else {
        return Err(Error::Configuration(format!(
            "source `{}` is a {} source, not a local path",
            source.source_id,
            source.transport.kind()
        )));
    };
    match fs::metadata(resolved) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(resolved.clone())),
        Ok(_) => Err(Error::Configuration(format!(
            "source `{}`: {configured} is not a directory",
            source.source_id
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io(resolved, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn tar_gz(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (path, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, contents.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn an_archive_wrapped_in_a_directory_is_renamed_to_the_index_name() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("source");

        install_archive(
            &tar_gz(&[("dsl/SKILL.md", "body"), ("dsl/ref/a.md", "a")]),
            "likec4-dsl",
            &root,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(root.join("likec4-dsl/SKILL.md")).unwrap(),
            "body"
        );
        assert_eq!(
            fs::read_to_string(root.join("likec4-dsl/ref/a.md")).unwrap(),
            "a"
        );
        assert!(!root.join(".extracted").exists());
    }

    #[test]
    fn an_archive_rooted_at_the_skill_is_given_the_index_name() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("source");

        install_archive(
            &tar_gz(&[("SKILL.md", "body"), ("ref/a.md", "a")]),
            "likec4-dsl",
            &root,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(root.join("likec4-dsl/SKILL.md")).unwrap(),
            "body"
        );
        assert_eq!(
            fs::read_to_string(root.join("likec4-dsl/ref/a.md")).unwrap(),
            "a"
        );
        assert!(!root.join(".extracted").exists());
    }

    #[test]
    #[should_panic(expected = "archive names are validated")]
    fn a_name_that_could_leave_the_root_is_a_programmer_error() {
        let temp = TempDir::new().unwrap();
        let _ = install_archive(
            &tar_gz(&[("SKILL.md", "body")]),
            "../escaped",
            &temp.path().join("a/source"),
        );
    }

    #[test]
    fn a_repository_is_named_for_the_last_segment_of_its_url() {
        for (url, name) in [
            ("https://github.com/mattpocock/skills.git", "skills"),
            ("https://github.com/owner/solo", "solo"),
            ("https://example.test/owner/solo/", "solo"),
            (
                "git@github.com:kepano/obsidian-skills.git",
                "obsidian-skills",
            ),
            ("git@example.test:solo.git", "solo"),
            ("/srv/git/solo.git", "solo"),
            ("solo", "solo"),
        ] {
            assert_eq!(repository_name(url), name, "{url}");
        }
    }

    #[test]
    fn a_short_coordinate_keeps_the_prefix_and_twelve_characters() {
        assert_eq!(
            short_coordinate("git:0123456789abcdef0123"),
            "git:0123456789ab"
        );
        assert_eq!(short_coordinate("git:abc"), "git:abc");
        assert_eq!(short_coordinate("unprefixed"), "unprefixed");
        // Cut by character: a byte offset could land inside one.
        assert_eq!(short_coordinate("x:ééééééééééééé"), "x:éééééééééééé");
    }

    #[test]
    fn a_commit_id_is_forty_or_sixty_four_lowercase_hex_digits() {
        assert!(is_commit_id(&"a1".repeat(20)));
        assert!(is_commit_id(&"a1".repeat(32)));
        assert!(!is_commit_id("abc123"));
        assert!(!is_commit_id(&"A1".repeat(20)));
        assert!(!is_commit_id(&format!("--upload-pack={}", "a".repeat(26))));
    }
}
