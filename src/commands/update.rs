//! `update` — the only command that resolves refs and fetches (ADR-0004).

use crate::commands::apply::{self, ApplyReport};
use crate::error::{Error, Failures, Result};
use crate::fetch;
use crate::generate::namespaced;
use crate::lock::{Lock, LockedSkill, LockedSource};
use crate::manifest::{Manifest, Source};
use crate::paths::Paths;
use crate::skill::{self, Discovery};
use crate::store::Store;
use std::collections::BTreeMap;

#[derive(Debug)]
pub struct UpdateReport {
    pub updated: Vec<String>,
    /// One line per skill whose lock entry changed.
    pub changes: Vec<String>,
    pub applied: Option<ApplyReport>,
    pub failures: Failures,
}

pub fn run(paths: &Paths, source_id: Option<&str>, no_apply: bool) -> Result<UpdateReport> {
    let manifest = Manifest::read(&paths.manifest)?;
    let previous = Lock::read(&paths.lock)?;
    let store = Store::new(&paths.store);

    let selected = select_sources(&manifest, source_id)?;
    let mut failures = Failures::new();
    let mut staged: BTreeMap<String, LockedSource> = BTreeMap::new();

    // Everything is staged before the lock changes: one fetch failure aborts.
    for source in &selected {
        let locked = stage(
            source,
            previous.sources.get(&source.source_id),
            &store,
            &mut failures,
        )?;
        staged.insert(source.source_id.clone(), locked);
    }

    let before = previous.clone();
    let lock = merge(&manifest, previous, staged, source_id);
    lock.write(&paths.lock)?;
    let changes = describe_changes(&before, &lock, &selected);

    let unlockable = unlockable_selections(&manifest, &lock);
    for missing in &unlockable {
        failures.push(format!(
            "`{missing}` could not be locked; adjust the manifest"
        ));
    }

    let applied = if no_apply || !unlockable.is_empty() {
        None
    } else {
        Some(apply::run_with(paths, &manifest, &lock)?)
    };
    if let Some(report) = &applied {
        for failure in report.failures.iter() {
            failures.push(failure);
        }
    }

    Ok(UpdateReport {
        updated: selected
            .iter()
            .map(|source| source.source_id.clone())
            .collect(),
        changes,
        applied,
        failures,
    })
}

/// What resolving the selected sources did to each skill's lock entry.
fn describe_changes(before: &Lock, after: &Lock, selected: &[&Source]) -> Vec<String> {
    let none = BTreeMap::new();
    let mut changes = Vec::new();
    for source in selected {
        let source_id = &source.source_id;
        let old = before.sources.get(source_id).map_or(&none, |s| &s.skills);
        let new = after.sources.get(source_id).map_or(&none, |s| &s.skills);
        for (skill, entry) in new {
            let name = namespaced(source_id, skill);
            let to = fetch::short_coordinate(&entry.coordinate);
            match old.get(skill) {
                None => changes.push(format!("{name}: added at {to}")),
                Some(previous) if previous == entry => {}
                Some(previous) if previous.coordinate == entry.coordinate => {
                    changes.push(format!("{name}: content changed at {to}"));
                }
                Some(previous) => changes.push(format!(
                    "{name}: {} -> {to}",
                    fetch::short_coordinate(&previous.coordinate)
                )),
            }
        }
        for name in old.keys().filter(|name| !new.contains_key(*name)) {
            changes.push(format!("{}: removed", namespaced(source_id, name)));
        }
    }
    changes
}

fn select_sources<'a>(manifest: &'a Manifest, source_id: Option<&str>) -> Result<Vec<&'a Source>> {
    match source_id {
        None => Ok(manifest
            .sources
            .values()
            .filter(|s| !s.transport.is_local())
            .collect()),
        Some(source_id) => {
            let source = manifest.source(source_id)?;
            if source.transport.is_local() {
                return Err(Error::Configuration(format!(
                    "source `{source_id}` is a local path; it is read directly by `apply`"
                )));
            }
            Ok(vec![source])
        }
    }
}

/// What one source is staged against.
pub(crate) struct Staging<'a> {
    pub source: &'a Source,
    pub previous: Option<&'a LockedSource>,
    pub store: &'a Store,
    /// Which discovered skills to lock.
    pub selects: &'a dyn Fn(&str) -> bool,
    /// Skills that have to be found; a missing one is a failure.
    pub required: &'a [String],
}

fn stage(
    source: &Source,
    previous: Option<&LockedSource>,
    store: &Store,
    failures: &mut Failures,
) -> Result<LockedSource> {
    let required: Vec<String> = source.skills.clone().unwrap_or_default();
    stage_selection(
        &Staging {
            source,
            previous,
            store,
            selects: &|name| source.selects(name),
            required: &required,
        },
        failures,
    )
}

/// Staging for an explicit set of skills, which `add` needs before the manifest
/// has been edited to select them.
pub(crate) fn stage_selection(
    staging: &Staging<'_>,
    failures: &mut Failures,
) -> Result<LockedSource> {
    let source = staging.source;
    let mut locked = LockedSource {
        kind: source
            .transport
            .lock_kind()
            .expect("only remote sources are staged"),
        url: source.transport.url(),
        git_ref: source.git_ref.clone(),
        dir: source.dir.clone(),
        skills: BTreeMap::new(),
    };

    match &source.transport {
        crate::manifest::Transport::WellKnown { endpoint } => {
            stage_well_known(staging, endpoint, &mut locked, failures)?;
        }
        _ => stage_git(staging, &mut locked, failures)?,
    }
    Ok(locked)
}

fn stage_git(
    staging: &Staging<'_>,
    locked: &mut LockedSource,
    failures: &mut Failures,
) -> Result<()> {
    let source = staging.source;
    let checkout = fetch::checkout(source, None)?;
    // The checkout directory is temporary: a skill at its root is the repository.
    let discovery = skill::discover_named(
        &checkout.root,
        source.dir.as_deref(),
        &fetch::repository_name(&source.transport.url()),
    )?;

    for found in &discovery.skills {
        if !(staging.selects)(&found.name) {
            continue;
        }
        let digest = staging.store.insert(&found.tree)?;
        locked.skills.insert(
            found.name.clone(),
            LockedSkill {
                path: skill::relative_path(&checkout.root, found),
                upstream_name: found.upstream_name.clone(),
                coordinate: checkout.coordinate.clone(),
                digest: digest.to_string(),
            },
        );
    }

    retain_previous(staging, &discovery, locked, failures);
    Ok(())
}

fn stage_well_known(
    staging: &Staging<'_>,
    endpoint: &str,
    locked: &mut LockedSource,
    failures: &mut Failures,
) -> Result<()> {
    let index = fetch::well_known_index(endpoint)?;
    let mut discovery = Discovery {
        invalid: index.invalid,
        ..Discovery::default()
    };

    for entry in index
        .entries
        .iter()
        .filter(|entry| (staging.selects)(&entry.name))
    {
        let fetched = fetch::archive_skill(endpoint, &entry.name, &entry.url, Some(&entry.digest))?;
        let mut found = skill::discover(&fetched.root, None)?;
        for skill in found.skills.drain(..) {
            let digest = staging.store.insert(&skill.tree)?;
            locked.skills.insert(
                skill.name.clone(),
                LockedSkill {
                    path: fetched.url_path.clone(),
                    upstream_name: skill.upstream_name.clone(),
                    coordinate: fetched.coordinate.clone(),
                    digest: digest.to_string(),
                },
            );
            discovery.skills.push(skill);
        }
        discovery.invalid.extend(found.invalid);
    }

    retain_previous(staging, &discovery, locked, failures);
    Ok(())
}

/// A structurally invalid skill keeps its previous valid lock entry (ADR-0004).
fn retain_previous(
    staging: &Staging<'_>,
    discovery: &Discovery,
    locked: &mut LockedSource,
    failures: &mut Failures,
) {
    let source_id = &staging.source.source_id;
    let previous_entry = |name: &str| {
        staging
            .previous
            .and_then(|previous| previous.skills.get(name))
    };

    for invalid in &discovery.invalid {
        if !(staging.selects)(&invalid.name) {
            continue;
        }
        failures.push(format!(
            "{}: {}",
            namespaced(source_id, &invalid.name),
            invalid.reason
        ));
        if let Some(entry) = previous_entry(&invalid.name) {
            locked.skills.insert(invalid.name.clone(), entry.clone());
        }
    }

    for selected in staging.required {
        if locked.skills.contains_key(selected)
            || discovery
                .invalid
                .iter()
                .any(|invalid| &invalid.name == selected)
        {
            continue;
        }
        failures.push(format!(
            "{}: not found in the source",
            namespaced(source_id, selected)
        ));
        if let Some(entry) = previous_entry(selected) {
            locked.skills.insert(selected.clone(), entry.clone());
        }
    }
}

/// Keeps untouched sources, drops sources the manifest no longer declares.
fn merge(
    manifest: &Manifest,
    previous: Lock,
    staged: BTreeMap<String, LockedSource>,
    source_id: Option<&str>,
) -> Lock {
    let mut sources = previous.sources;
    if source_id.is_none() {
        sources.retain(|source_id, _| {
            manifest
                .sources
                .get(source_id)
                .is_some_and(|source| !source.transport.is_local())
        });
    }
    sources.extend(staged);
    if source_id.is_none() {
        assert!(
            sources.keys().all(|locked| manifest
                .sources
                .get(locked)
                .is_some_and(|source| !source.transport.is_local())),
            "a full update locks exactly the manifest's remote sources"
        );
    }
    Lock { sources }
}

fn unlockable_selections(manifest: &Manifest, lock: &Lock) -> Vec<String> {
    let mut missing = Vec::new();
    for source in manifest.sources.values() {
        if source.transport.is_local() {
            continue;
        }
        for selected in source.skills.iter().flatten() {
            if lock.skill(&source.source_id, selected).is_none() {
                missing.push(namespaced(&source.source_id, selected));
            }
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::*;
    use std::fs;

    #[test]
    fn resolves_a_git_source_into_the_lock_and_deploys_it() {
        let home = home();
        let upstream = git_origin(&[("skills/handoff/SKILL.md", &skill_text("handoff", "body\n"))]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\ndir = \"skills\"\n",
                upstream.path().display()
            ),
        );

        let report = run(&home.paths, None, false).unwrap();

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let lock = Lock::read(&home.paths.lock).unwrap();
        let entry = lock.skill("mp", "handoff").unwrap();
        assert_eq!(entry.path, "skills/handoff");
        assert_eq!(entry.upstream_name, "handoff");
        assert!(entry.coordinate.starts_with("git:"));
        assert!(entry.digest.starts_with("sha256:"));
        assert!(home.paths.targets[0].join("mp-handoff/SKILL.md").is_file());
    }

    /// A repository whose root holds `SKILL.md` used to be named `checkout`,
    /// after the temporary directory it was fetched into.
    #[test]
    fn a_repository_that_is_one_skill_is_named_for_the_repository() {
        let home = home();
        let (_upstream, url) = git_origin_named(
            "solo.git",
            &[
                ("SKILL.md", &skill_text("upstream", "body\n")),
                ("ref/a.md", "a"),
            ],
        );
        write_manifest(
            &home,
            &format!("version = 1\n[sources.mp]\ngit = \"{url}\"\nskills = [\"solo\"]\n"),
        );

        let report = run(&home.paths, None, false).unwrap();

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let lock = Lock::read(&home.paths.lock).unwrap();
        let names: Vec<&String> = lock.sources["mp"].skills.keys().collect();
        assert_eq!(names, ["solo"]);
        assert_eq!(lock.skill("mp", "solo").unwrap().path, "");
        assert_eq!(lock.skill("mp", "solo").unwrap().upstream_name, "upstream");
        assert!(home.paths.targets[0].join("mp-solo/ref/a.md").is_file());

        // The lock alone is enough to fetch it again.
        crate::fsx::remove_tree(&home.paths.store).unwrap();
        let hydrated = crate::commands::hydrate::run(&home.paths).unwrap();
        assert!(hydrated.failures.is_empty(), "{:?}", hydrated.failures);
        assert_eq!(hydrated.added, ["mp-solo"]);
    }

    /// `update` used to print only the source IDs it resolved. Each skill
    /// whose lock entry changed is now listed with where it moved from and to.
    #[test]
    fn reports_what_each_update_did_to_every_skill() {
        let home = home();
        let upstream = git_origin(&[
            ("handoff/SKILL.md", &skill_text("handoff", "one\n")),
            ("tdd/SKILL.md", &skill_text("tdd", "one\n")),
            ("steady/SKILL.md", &skill_text("steady", "one\n")),
        ]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\n",
                upstream.path().display()
            ),
        );
        let short = |home: &Home, skill: &str| {
            let lock = Lock::read(&home.paths.lock).unwrap();
            fetch::short_coordinate(&lock.skill("mp", skill).unwrap().coordinate)
        };

        let first = run(&home.paths, None, true).unwrap();
        let old = short(&home, "handoff");
        assert_eq!(
            first.changes,
            [
                format!("mp-handoff: added at {old}"),
                format!("mp-steady: added at {old}"),
                format!("mp-tdd: added at {old}"),
            ]
        );

        fs::remove_dir_all(upstream.path().join("tdd")).unwrap();
        git_commit(
            &upstream,
            &[
                ("handoff/SKILL.md", &skill_text("handoff", "two\n")),
                ("wizard/SKILL.md", &skill_text("wizard", "one\n")),
            ],
        );
        let second = run(&home.paths, None, true).unwrap();
        let new = short(&home, "handoff");
        assert_ne!(old, new);
        assert_eq!(
            second.changes,
            [
                format!("mp-handoff: {old} -> {new}"),
                format!("mp-steady: {old} -> {new}"),
                format!("mp-wizard: added at {new}"),
                "mp-tdd: removed".to_string(),
            ]
        );

        assert!(run(&home.paths, None, true).unwrap().changes.is_empty());
    }

    #[test]
    fn no_apply_leaves_the_deployed_tree_alone() {
        let home = home();
        let upstream = git_origin(&[("handoff/SKILL.md", &skill_text("handoff", "body\n"))]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\n",
                upstream.path().display()
            ),
        );

        let report = run(&home.paths, None, true).unwrap();

        assert!(report.applied.is_none());
        assert!(!home.paths.current.exists());
        assert!(
            Lock::read(&home.paths.lock)
                .unwrap()
                .skill("mp", "handoff")
                .is_some()
        );
    }

    #[test]
    fn a_fetch_failure_leaves_the_lock_unchanged() {
        let home = home();
        write_manifest(
            &home,
            "version = 1\n[sources.mp]\ngit = \"/nonexistent/repo.git\"\n",
        );
        write_lock(&home, "version = 1\n");

        let error = run(&home.paths, None, false).unwrap_err();

        assert!(matches!(error, Error::Git(_)));
        assert_eq!(
            fs::read_to_string(&home.paths.lock).unwrap(),
            "version = 1\n"
        );
    }

    #[test]
    fn an_invalid_skill_keeps_its_previous_entry_while_siblings_advance() {
        let home = home();
        let upstream = git_origin(&[
            ("handoff/SKILL.md", &skill_text("handoff", "one\n")),
            ("tdd/SKILL.md", &skill_text("tdd", "one\n")),
        ]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\n",
                upstream.path().display()
            ),
        );
        run(&home.paths, None, false).unwrap();
        let before = Lock::read(&home.paths.lock).unwrap();

        git_commit(
            &upstream,
            &[
                ("handoff/SKILL.md", "broken, no frontmatter\n"),
                ("tdd/SKILL.md", &skill_text("tdd", "two\n")),
            ],
        );
        let report = run(&home.paths, None, false).unwrap();

        assert!(
            report
                .failures
                .iter()
                .any(|failure| failure.starts_with("mp-handoff:"))
        );
        let after = Lock::read(&home.paths.lock).unwrap();
        assert_eq!(after.skill("mp", "handoff"), before.skill("mp", "handoff"));
        assert_ne!(after.skill("mp", "tdd"), before.skill("mp", "tdd"));
        assert!(home.paths.targets[0].join("mp-handoff").exists());
        assert_eq!(
            fs::read_to_string(home.paths.targets[0].join("mp-tdd/SKILL.md"))
                .unwrap()
                .lines()
                .last(),
            Some("two")
        );
    }

    #[test]
    fn a_selected_skill_that_does_not_exist_is_reported_and_blocks_apply() {
        let home = home();
        let upstream = git_origin(&[("handoff/SKILL.md", &skill_text("handoff", "body\n"))]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\nskills = [\"handoff\", \"absent\"]\n",
                upstream.path().display()
            ),
        );

        let report = run(&home.paths, None, false).unwrap();

        assert!(report.applied.is_none());
        assert!(
            report
                .failures
                .iter()
                .any(|failure| failure.contains("mp-absent"))
        );
        assert!(
            Lock::read(&home.paths.lock)
                .unwrap()
                .skill("mp", "handoff")
                .is_some()
        );
    }

    #[test]
    fn updating_one_source_id_leaves_other_sources_untouched() {
        let home = home();
        let one = git_origin(&[("handoff/SKILL.md", &skill_text("handoff", "one\n"))]);
        let two = git_origin(&[("tdd/SKILL.md", &skill_text("tdd", "one\n"))]);
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\n\n[sources.kp]\ngit = \"{}\"\n",
                one.path().display(),
                two.path().display()
            ),
        );
        run(&home.paths, None, false).unwrap();
        let before = Lock::read(&home.paths.lock).unwrap();

        git_commit(
            &one,
            &[("handoff/SKILL.md", &skill_text("handoff", "two\n"))],
        );
        git_commit(&two, &[("tdd/SKILL.md", &skill_text("tdd", "two\n"))]);
        run(&home.paths, Some("mp"), false).unwrap();

        let after = Lock::read(&home.paths.lock).unwrap();
        assert_ne!(after.skill("mp", "handoff"), before.skill("mp", "handoff"));
        assert_eq!(after.skill("kp", "tdd"), before.skill("kp", "tdd"));
    }

    #[test]
    fn a_source_removed_from_the_manifest_leaves_the_lock() {
        let home = home();
        let one = git_origin(&[("handoff/SKILL.md", &skill_text("handoff", "one\n"))]);
        let two = git_origin(&[("tdd/SKILL.md", &skill_text("tdd", "one\n"))]);
        let both = format!(
            "version = 1\n[sources.mp]\ngit = \"{}\"\n\n[sources.kp]\ngit = \"{}\"\n",
            one.path().display(),
            two.path().display()
        );
        write_manifest(&home, &both);
        run(&home.paths, None, false).unwrap();
        assert!(home.paths.targets[0].join("kp-tdd").exists());

        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\n",
                one.path().display()
            ),
        );
        run(&home.paths, None, false).unwrap();

        let lock = Lock::read(&home.paths.lock).unwrap();
        assert!(lock.sources.contains_key("mp"));
        assert!(!lock.sources.contains_key("kp"));
        assert!(!home.paths.targets[0].join("kp-tdd").exists());
    }

    #[test]
    fn a_local_source_id_cannot_be_updated() {
        let home = home();
        write_manifest(
            &home,
            "version = 1\n[sources.me]\npath = \"{home}/etc/ai/skills\"\n",
        );
        assert!(run(&home.paths, Some("me"), false).is_err());
    }

    #[test]
    fn a_pinned_ref_resolves_to_the_same_coordinate_every_time() {
        let home = home();
        let upstream = git_origin(&[("handoff/SKILL.md", &skill_text("handoff", "one\n"))]);
        git_tag(&upstream, "v1");
        git_commit(
            &upstream,
            &[("handoff/SKILL.md", &skill_text("handoff", "two\n"))],
        );
        write_manifest(
            &home,
            &format!(
                "version = 1\n[sources.mp]\ngit = \"{}\"\nref = \"v1\"\n",
                upstream.path().display()
            ),
        );

        run(&home.paths, None, false).unwrap();
        let first = Lock::read(&home.paths.lock).unwrap();
        run(&home.paths, None, false).unwrap();
        let second = Lock::read(&home.paths.lock).unwrap();

        assert_eq!(first, second);
        assert_eq!(
            fs::read_to_string(home.paths.targets[0].join("mp-handoff/SKILL.md"))
                .unwrap()
                .lines()
                .last(),
            Some("one")
        );
    }
}
