//! Tarball extraction that refuses anything a skill may not contain (ADR-0010).

use crate::error::{Error, IoContext, Result};
use flate2::read::GzDecoder;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// What one archive may expand to. The download is capped at 64 MiB compressed
/// and gzip can expand that a thousandfold; skills are text and small scripts,
/// so four times the download cap is far above any real one.
const EXTRACTED_BYTES_MAX: u64 = 256 * 1024 * 1024;
/// Every entry occupies a header block, so empty entries are not free.
const HEADER_BYTES: u64 = 512;

/// Extracts a gzipped tar into `dest`, validating every path before writing it.
pub fn extract_tar_gz(bytes: &[u8], dest: &Path) -> Result<()> {
    extract_tar_gz_within(bytes, dest, EXTRACTED_BYTES_MAX)
}

fn extract_tar_gz_within(bytes: &[u8], dest: &Path, extracted_bytes_max: u64) -> Result<()> {
    let mut budget = extracted_bytes_max;
    fs::create_dir_all(dest).at(dest)?;
    let mut archive = tar::Archive::new(GzDecoder::new(bytes));
    let entries = archive
        .entries()
        .map_err(|error| Error::Archive(format!("unreadable archive: {error}")))?;

    for entry in entries {
        let mut entry =
            entry.map_err(|error| Error::Archive(format!("unreadable archive entry: {error}")))?;
        let path = entry
            .path()
            .map_err(|error| Error::Archive(format!("unreadable archive path: {error}")))?
            .into_owned();
        let relative = safe_relative_path(&path)?;
        // Charged from the header, before any of the entry is read or written.
        budget = budget
            .checked_sub(HEADER_BYTES.saturating_add(entry.size()))
            .ok_or_else(|| {
                Error::Archive(format!(
                    "archive expands past the {extracted_bytes_max}-byte limit at {}",
                    path.display()
                ))
            })?;

        let kind = entry.header().entry_type();
        let destination = dest.join(&relative);
        assert!(
            destination.starts_with(dest),
            "an extracted path stays under the destination"
        );
        assert!(
            destination != dest,
            "an extracted path is below the destination"
        );
        if kind.is_pax_global_extensions() {
            // Archive-wide metadata, such as the commit `git archive` records.
            continue;
        }
        if kind.is_dir() {
            fs::create_dir_all(&destination).at(&destination)?;
            continue;
        }
        if !kind.is_file() {
            return Err(Error::Archive(format!(
                "{}: archives may contain only regular files and directories",
                path.display()
            )));
        }

        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }
        let mut contents = Vec::new();
        entry
            .read_to_end(&mut contents)
            .map_err(|error| Error::Archive(format!("{}: {error}", path.display())))?;
        fs::write(&destination, contents).at(&destination)?;
        // The executable bit is part of a skill's content digest (ADR-0012).
        let mode = entry
            .header()
            .mode()
            .map_err(|error| Error::Archive(format!("{}: {error}", path.display())))?;
        if mode & 0o111 != 0 {
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .at(&destination)?;
        }
    }
    Ok(())
}

/// Collapses a single wrapping directory so `dest` is the skill directory itself.
pub fn skill_root(dest: &Path) -> Result<PathBuf> {
    if dest.join(crate::skill::SKILL_FILE).is_file() {
        return Ok(dest.to_path_buf());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dest)
        .at(dest)?
        .map(|entry| entry.at(dest).map(|e| e.path()))
        .collect::<Result<_>>()?;
    entries.retain(|entry| entry.is_dir());
    match entries.as_slice() {
        [only] if only.join(crate::skill::SKILL_FILE).is_file() => Ok(only.clone()),
        _ => Ok(dest.to_path_buf()),
    }
}

fn safe_relative_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Err(Error::Archive(format!(
            "{}: absolute archive path",
            path.display()
        )));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(Error::Archive(format!(
                    "{}: archive path escapes the extraction root",
                    path.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::Archive(format!(
                    "{}: absolute archive path",
                    path.display()
                )));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(Error::Archive(
            "archive entry has an empty path".to_string(),
        ));
    }
    assert!(
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
        "a safe path is made of plain names only"
    );
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;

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

    /// The tar builder refuses malicious paths, so the header name is written directly.
    fn tar_gz_raw_path(path: &str, contents: &str) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        let name = &mut header.as_old_mut().name;
        name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        builder.append(&header, contents.as_bytes()).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn tar_gz_with_link(link: &str, target: &str) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder.append_link(&mut header, link, target).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn extracts_files_and_directories() {
        let dir = TempDir::new().unwrap();
        extract_tar_gz(
            &tar_gz(&[("SKILL.md", "body"), ("ref/one.md", "one")]),
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("SKILL.md")).unwrap(),
            "body"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("ref/one.md")).unwrap(),
            "one"
        );
    }

    /// A small download can expand without bound, so extraction stops at a
    /// byte budget charged per entry: data plus the header block.
    #[test]
    fn stops_at_the_extraction_budget() {
        let dir = TempDir::new().unwrap();
        let big = "x".repeat(2000);
        let error = extract_tar_gz_within(
            &tar_gz(&[("SKILL.md", "body"), ("big.md", &big)]),
            dir.path(),
            2000,
        )
        .unwrap_err();
        assert!(error.to_string().contains("2000-byte limit at big.md"));
        assert!(!dir.path().join("big.md").exists());

        let many: Vec<(String, &str)> = (0..5).map(|n| (format!("{n}.md"), "")).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(p, c)| (p.as_str(), *c)).collect();
        let dir = TempDir::new().unwrap();
        assert!(extract_tar_gz_within(&tar_gz(&many), dir.path(), 4 * HEADER_BYTES).is_err());
        let dir = TempDir::new().unwrap();
        extract_tar_gz_within(&tar_gz(&many), dir.path(), 5 * HEADER_BYTES).unwrap();
    }

    /// Scripts a skill ships must stay runnable: extraction used to write
    /// every file without the executable bit.
    #[test]
    fn keeps_the_executable_bit_and_nothing_else_of_the_mode() {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (path, mode) in [("run.sh", 0o700), ("SKILL.md", 0o666)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(mode);
            header.set_cksum();
            builder.append_data(&mut header, path, &b"x"[..]).unwrap();
        }
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        let dir = TempDir::new().unwrap();

        extract_tar_gz(&bytes, dir.path()).unwrap();

        let mode = |name: &str| {
            fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("run.sh"), 0o755);
        assert_eq!(mode("SKILL.md") & 0o111, 0);
    }

    /// `git archive` opens every tarball with a pax global header, which is
    /// metadata about the archive and not a file inside the skill.
    #[test]
    fn skips_a_pax_global_header() {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let comment = "52 comment=0123456789abcdef0123456789abcdef01234567\n";
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_path("pax_global_header").unwrap();
        header.set_size(comment.len() as u64);
        header.set_mode(0o666);
        header.set_cksum();
        builder.append(&header, comment.as_bytes()).unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "dsl/SKILL.md", &b"body"[..])
            .unwrap();
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        let dir = TempDir::new().unwrap();

        extract_tar_gz(&bytes, dir.path()).unwrap();

        assert_eq!(
            fs::read_to_string(dir.path().join("dsl/SKILL.md")).unwrap(),
            "body"
        );
        assert!(!dir.path().join("pax_global_header").exists());
    }

    #[test]
    fn rejects_paths_that_escape_the_root() {
        let dir = TempDir::new().unwrap();
        let error = extract_tar_gz(&tar_gz_raw_path("../escape.md", "x"), dir.path()).unwrap_err();
        assert!(error.to_string().contains("escapes"));
        assert!(!dir.path().parent().unwrap().join("escape.md").exists());
    }

    #[test]
    fn rejects_absolute_paths() {
        let dir = TempDir::new().unwrap();
        let error = extract_tar_gz(&tar_gz_raw_path("/etc/passwd", "x"), dir.path()).unwrap_err();
        assert!(error.to_string().contains("absolute"));
    }

    #[test]
    fn rejects_links() {
        let dir = TempDir::new().unwrap();
        let error =
            extract_tar_gz(&tar_gz_with_link("link.md", "/etc/passwd"), dir.path()).unwrap_err();
        assert!(error.to_string().contains("regular files"));
    }

    #[test]
    fn skill_root_unwraps_a_single_wrapping_directory() {
        let dir = TempDir::new().unwrap();
        extract_tar_gz(&tar_gz(&[("likec4-dsl/SKILL.md", "body")]), dir.path()).unwrap();
        assert_eq!(
            skill_root(dir.path()).unwrap(),
            dir.path().join("likec4-dsl")
        );
    }

    #[test]
    fn skill_root_keeps_a_root_that_is_already_the_skill() {
        let dir = TempDir::new().unwrap();
        extract_tar_gz(
            &tar_gz(&[("SKILL.md", "body"), ("ref/one.md", "one")]),
            dir.path(),
        )
        .unwrap();
        assert_eq!(skill_root(dir.path()).unwrap(), dir.path());
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        #[derive(Debug, Clone)]
        struct Entry {
            segments: Vec<&'static str>,
            absolute: bool,
            kind: tar::EntryType,
            contents: Vec<u8>,
        }

        /// Mostly well-formed, so extraction usually gets past the first
        /// entries and a hostile one lands in a tree that already has content.
        fn entry() -> impl Strategy<Value = Entry> {
            (
                proptest::collection::vec(
                    prop_oneof![
                        6 => proptest::sample::select(vec!["a", "b", "c", "SKILL.md"]),
                        1 => proptest::sample::select(vec!["..", ".", ""]),
                    ],
                    1..5,
                ),
                proptest::bool::weighted(0.1),
                prop_oneof![
                    8 => proptest::sample::select(vec![
                        tar::EntryType::Regular,
                        tar::EntryType::Directory,
                    ]),
                    1 => proptest::sample::select(vec![
                        tar::EntryType::Symlink,
                        tar::EntryType::Link,
                        tar::EntryType::Fifo,
                        tar::EntryType::XGlobalHeader,
                    ]),
                ],
                proptest::collection::vec(any::<u8>(), 0..16),
            )
                .prop_map(|(segments, absolute, kind, contents)| Entry {
                    segments,
                    absolute,
                    kind,
                    contents,
                })
        }

        /// Header names and link targets are written raw: the tar builder
        /// would refuse most of these paths.
        fn archive(entries: &[Entry], outside: &Path) -> Vec<u8> {
            let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
            for entry in entries {
                let relative = entry.segments.join("/");
                let name = if entry.absolute {
                    format!("{}/{relative}", outside.display())
                } else {
                    relative
                };
                let carries_data = matches!(
                    entry.kind,
                    tar::EntryType::Regular | tar::EntryType::XGlobalHeader
                );
                let contents: &[u8] = if carries_data { &entry.contents } else { &[] };
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(entry.kind);
                header.set_size(contents.len() as u64);
                header.set_mode(0o755);
                let old = header.as_old_mut();
                let length = name.len().min(old.name.len());
                old.name[..length].copy_from_slice(&name.as_bytes()[..length]);
                let target = outside.join("linked").display().to_string();
                let length = target.len().min(old.linkname.len());
                old.linkname[..length].copy_from_slice(&target.as_bytes()[..length]);
                header.set_cksum();
                builder.append(&header, contents).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// Goal: whatever an archive holds, extraction writes only
            /// regular files and directories, and only under its destination
            /// (ADR-0010).
            /// Method: an invariant over archives whose entries mix `..`,
            /// absolute paths, links, and special files. The oracle is the
            /// filesystem afterwards, whether extraction succeeded or not.
            #[test]
            fn extraction_stays_inside_its_destination(
                entries in proptest::collection::vec(entry(), 0..8),
            ) {
                let temp = TempDir::new().unwrap();
                let destination = temp.path().join("destination");
                let outside = temp.path().join("outside");

                let _ = extract_tar_gz(&archive(&entries, &outside), &destination);

                let beside: Vec<_> = fs::read_dir(temp.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                prop_assert_eq!(beside, [std::ffi::OsString::from("destination")]);
                prop_assert!(crate::tree::Tree::read(&destination).is_ok());
            }
        }
    }
}
