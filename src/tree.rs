//! Semantic file tree: reading, hashing (ADR-0012), and materialization.

use crate::error::{Error, IoContext, Result};
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Versions the canonical stream independently from the lock schema.
const STREAM_MARKER: &[u8] = b"skill-tree-v1\n";

/// A repository's own state: a directory, or a file in a worktree or submodule.
const GIT_ENTRY: &str = ".git";

const FILE_MODE: u32 = 0o644;
const EXECUTABLE_MODE: u32 = 0o755;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest(String);

impl Digest {
    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.strip_prefix("sha256:")?;
        let well_formed = hex.len() == 64
            && hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
        well_formed.then(|| Digest(text.to_string()))
    }

    /// The store lays entries out as `sha256/<hex>`.
    pub fn store_relative_path(&self) -> PathBuf {
        let (algorithm, hex) = self
            .0
            .split_once(':')
            .expect("digest is algorithm-prefixed");
        Path::new(algorithm).join(hex)
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
pub struct TreeFile {
    pub rel: String,
    pub executable: bool,
    pub abs: PathBuf,
}

/// The regular files physically inside one directory, in canonical order.
#[derive(Debug, Clone)]
pub struct Tree {
    root: PathBuf,
    files: Vec<TreeFile>,
}

impl Tree {
    pub fn read(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let mut files = Vec::new();
        collect(root, root, &mut files)?;
        files.sort_by(|a, b| a.rel.as_bytes().cmp(b.rel.as_bytes()));
        assert!(
            files
                .windows(2)
                .all(|pair| pair[0].rel.as_bytes() < pair[1].rel.as_bytes()),
            "a tree lists each path once, in bytewise order"
        );
        Ok(Tree {
            root: root.to_path_buf(),
            files,
        })
    }

    pub fn digest(&self) -> Result<Digest> {
        let mut hasher = Sha256::new();
        hasher.update(STREAM_MARKER);
        for file in &self.files {
            let contents = fs::read(&file.abs).at(&file.abs)?;
            hasher.update((file.rel.len() as u64).to_le_bytes());
            hasher.update(file.rel.as_bytes());
            hasher.update([u8::from(file.executable)]);
            hasher.update((contents.len() as u64).to_le_bytes());
            hasher.update(&contents);
        }
        let digest = format!("sha256:{}", hex(&hasher.finalize()));
        assert!(Digest::parse(&digest).is_some(), "a computed digest parses");
        Ok(Digest(digest))
    }

    #[cfg(test)]
    pub fn files(&self) -> &[TreeFile] {
        &self.files
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn read_file(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        match self.files.iter().find(|file| file.rel == rel) {
            Some(file) => fs::read(&file.abs).at(&file.abs).map(Some),
            None => Ok(None),
        }
    }

    pub fn materialize_into(&self, dest: impl AsRef<Path>) -> Result<()> {
        let dest = dest.as_ref();
        fs::create_dir_all(dest).at(dest)?;
        for file in &self.files {
            let target = dest.join(&file.rel);
            assert!(target.starts_with(dest), "a tree path stays under its root");
            assert!(target != dest, "a tree path names a file below its root");
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).at(parent)?;
            }
            fs::copy(&file.abs, &target).at(&target)?;
            let mode = if file.executable {
                EXECUTABLE_MODE
            } else {
                FILE_MODE
            };
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).at(&target)?;
        }
        Ok(())
    }
}

/// The digest of a byte stream, for archives fetched whole.
pub fn sha256(bytes: &[u8]) -> Digest {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Digest(format!("sha256:{}", hex(&hasher.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<TreeFile>) -> Result<()> {
    let entries = fs::read_dir(dir).at(dir)?;
    for entry in entries {
        let entry = entry.at(dir)?;
        // Version-control state is never skill content (ADR-0017).
        if entry.file_name() == GIT_ENTRY {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).at(&path)?;
        if metadata.is_dir() {
            collect(root, &path, files)?;
        } else if metadata.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("walked path is under root")
                .to_str()
                .ok_or_else(|| Error::NonUtf8Path(path.clone()))?
                .to_string();
            assert!(!rel.is_empty(), "a walked file has a name below the root");
            assert!(!rel.starts_with('/'), "a walked path is relative");
            files.push(TreeFile {
                rel,
                executable: metadata.permissions().mode() & 0o111 != 0,
                abs: path,
            });
        } else {
            return Err(Error::IrregularEntry(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn set_executable(root: &Path, rel: &str) {
        let path = root.join(rel);
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(perms.mode() | 0o111);
        fs::set_permissions(path, perms).unwrap();
    }

    fn digest_of(root: &Path) -> Digest {
        Tree::read(root).unwrap().digest().unwrap()
    }

    fn fixture(files: &[(&str, &str)]) -> TempDir {
        let dir = TempDir::new().unwrap();
        for (rel, contents) in files {
            write(dir.path(), rel, contents);
        }
        dir
    }

    #[test]
    fn digest_is_prefixed_hex_sha256() {
        let dir = fixture(&[("SKILL.md", "body")]);
        let Digest(text) = digest_of(dir.path());
        let hex = text.strip_prefix("sha256:").expect("sha256 prefix");
        assert_eq!(hex.len(), 64);
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
        );
    }

    #[test]
    fn identical_content_digests_identically() {
        let a = fixture(&[("SKILL.md", "body"), ("ref/one.md", "one")]);
        let b = fixture(&[("ref/one.md", "one"), ("SKILL.md", "body")]);
        assert_eq!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn content_change_changes_digest() {
        let a = fixture(&[("SKILL.md", "body")]);
        let b = fixture(&[("SKILL.md", "other")]);
        assert_ne!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn rename_changes_digest() {
        let a = fixture(&[("one.md", "x")]);
        let b = fixture(&[("two.md", "x")]);
        assert_ne!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn moving_content_between_files_changes_digest() {
        let a = fixture(&[("a.md", "xy"), ("b.md", "z")]);
        let b = fixture(&[("a.md", "x"), ("b.md", "yz")]);
        assert_ne!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn executable_bit_changes_digest() {
        let a = fixture(&[("run.sh", "#!/bin/sh")]);
        let b = fixture(&[("run.sh", "#!/bin/sh")]);
        let before = digest_of(b.path());
        set_executable(b.path(), "run.sh");
        assert_eq!(digest_of(a.path()), before);
        assert_ne!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn empty_directories_do_not_contribute() {
        let a = fixture(&[("SKILL.md", "body")]);
        let b = fixture(&[("SKILL.md", "body")]);
        fs::create_dir_all(b.path().join("empty/nested")).unwrap();
        assert_eq!(digest_of(a.path()), digest_of(b.path()));
    }

    #[test]
    fn non_executable_permission_bits_do_not_contribute() {
        let a = fixture(&[("SKILL.md", "body")]);
        let b = fixture(&[("SKILL.md", "body")]);
        fs::set_permissions(b.path().join("SKILL.md"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(digest_of(a.path()), digest_of(b.path()));
    }

    /// A skill directory that is itself a repository, or holds one, used to
    /// carry the whole `.git` into the digest and the deployed tree.
    #[test]
    fn git_entries_are_not_part_of_a_tree() {
        let plain = fixture(&[("SKILL.md", "body"), ("ref/one.md", "one")]);
        let repository = fixture(&[
            ("SKILL.md", "body"),
            ("ref/one.md", "one"),
            (".git/HEAD", "ref: refs/heads/main"),
            (".git/objects/ab/cdef", "blob"),
            ("ref/.git", "gitdir: ../.git/modules/ref"),
        ]);

        let tree = Tree::read(repository.path()).unwrap();

        let rels: Vec<&str> = tree.files().iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, ["SKILL.md", "ref/one.md"]);
        assert_eq!(tree.digest().unwrap(), digest_of(plain.path()));
        // Other dot-entries are content like any other.
        let dotted = fixture(&[("SKILL.md", "body"), (".gitignore", "x")]);
        assert_eq!(Tree::read(dotted.path()).unwrap().files().len(), 2);
    }

    #[test]
    fn symlinks_to_files_and_directories_are_rejected() {
        let file = fixture(&[("SKILL.md", "body")]);
        std::os::unix::fs::symlink(file.path().join("SKILL.md"), file.path().join("link.md"))
            .unwrap();
        assert!(Tree::read(file.path()).is_err());

        let dir = fixture(&[("SKILL.md", "body"), ("ref/one.md", "one")]);
        std::os::unix::fs::symlink(dir.path().join("ref"), dir.path().join("linked")).unwrap();
        assert!(Tree::read(dir.path()).is_err());
    }

    #[test]
    fn files_are_listed_in_bytewise_relative_path_order() {
        let dir = fixture(&[("b.md", ""), ("a/z.md", ""), ("a.md", ""), ("SKILL.md", "")]);
        let tree = Tree::read(dir.path()).unwrap();
        let rels: Vec<&str> = tree.files().iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, ["SKILL.md", "a.md", "a/z.md", "b.md"]);
    }

    #[test]
    fn materialize_reproduces_files_and_executable_bits() {
        let src = fixture(&[("SKILL.md", "body"), ("ref/run.sh", "#!/bin/sh")]);
        set_executable(src.path(), "ref/run.sh");
        let dest = TempDir::new().unwrap();
        let out = dest.path().join("out");

        Tree::read(src.path())
            .unwrap()
            .materialize_into(&out)
            .unwrap();

        assert_eq!(fs::read_to_string(out.join("SKILL.md")).unwrap(), "body");
        assert_eq!(
            fs::read_to_string(out.join("ref/run.sh")).unwrap(),
            "#!/bin/sh"
        );
        let mode = fs::metadata(out.join("ref/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0);
        assert!(
            fs::metadata(out.join("SKILL.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                == 0
        );
        assert_eq!(digest_of(&out), digest_of(src.path()));
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use std::collections::BTreeMap;

        type Files = BTreeMap<String, (Vec<u8>, bool)>;

        /// Directory names end in `_` and file names cannot, so no path is
        /// both, even on a case-insensitive filesystem (macOS).
        fn files() -> impl Strategy<Value = Files> {
            proptest::collection::btree_map(
                "([a-z]{1,2}_/){0,2}[a-z]{1,4}",
                (proptest::collection::vec(any::<u8>(), 0..24), any::<bool>()),
                1..6,
            )
        }

        fn on_disk(files: &Files) -> TempDir {
            let dir = TempDir::new().unwrap();
            for (rel, (contents, executable)) in files {
                let path = dir.path().join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, contents).unwrap();
                let mode = if *executable { 0o755 } else { 0o644 };
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            dir
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            /// Goal: a tree copied into the store or a generation is the
            /// tree that was hashed.
            /// Method: round trip. Materialize, read the copy back, and
            /// compare digest, paths, and executable bits with the original.
            #[test]
            fn a_materialized_tree_hashes_like_its_source(files in files()) {
                let source = on_disk(&files);
                let tree = Tree::read(source.path()).unwrap();
                let copy = TempDir::new().unwrap();
                let out = copy.path().join("out");

                tree.materialize_into(&out).unwrap();

                let copied = Tree::read(&out).unwrap();
                prop_assert_eq!(copied.digest().unwrap(), tree.digest().unwrap());
                let shape = |tree: &Tree| -> Vec<(String, bool)> {
                    tree.files().iter().map(|f| (f.rel.clone(), f.executable)).collect()
                };
                prop_assert_eq!(shape(&copied), shape(&tree));
                let expected: Vec<(String, bool)> =
                    files.iter().map(|(rel, (_, exe))| (rel.clone(), *exe)).collect();
                prop_assert_eq!(shape(&tree), expected);
            }

            /// Goal: the digest notices every kind of change (ADR-0012).
            /// Method: metamorphic. Change one file's content, executable
            /// bit, or name, and the digest must differ from the original's.
            #[test]
            fn any_single_change_changes_the_digest(
                files in files(),
                pick in any::<proptest::sample::Index>(),
                change in 0..3u8,
            ) {
                let rel = pick.get(&files.keys().cloned().collect::<Vec<_>>()).clone();
                let mut changed = files.clone();
                let (mut contents, executable) = changed.remove(&rel).unwrap();
                match change {
                    0 => {
                        contents.push(0);
                        changed.insert(rel, (contents, executable));
                    }
                    1 => {
                        changed.insert(rel, (contents, !executable));
                    }
                    _ => {
                        changed.insert(format!("{rel}0"), (contents, executable));
                    }
                }

                prop_assert_ne!(digest_of(on_disk(&files).path()), digest_of(on_disk(&changed).path()));
            }
        }
    }
}
