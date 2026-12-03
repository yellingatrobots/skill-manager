//! Format-preserving edits to `skills` selections in the manifest.

use crate::error::{Error, Result};
use toml_edit::{Array, DocumentMut, Item, Value};

/// What an edit did to the manifest text.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    Changed(String),
    /// The selection was already in the state the caller asked for.
    Unchanged,
}

pub fn selects_all(text: &str, source_id: &str) -> Result<bool> {
    Ok(skills_array(&parse(text)?, source_id).is_none())
}

pub fn add_skill(text: &str, source_id: &str, skill: &str) -> Result<Edit> {
    let mut document = parse(text)?;
    let array = skills_array_mut(&mut document, source_id)?;
    if contains(array, skill) {
        return Ok(Edit::Unchanged);
    }
    array.push(skill);
    assert!(contains(array, skill), "an added skill is selected");
    Ok(Edit::Changed(document.to_string()))
}

pub fn remove_skill(text: &str, source_id: &str, skill: &str) -> Result<Edit> {
    let mut document = parse(text)?;
    let array = skills_array_mut(&mut document, source_id)?;
    let Some(index) = position(array, skill) else {
        return Ok(Edit::Unchanged);
    };
    array.remove(index);
    assert!(
        !contains(array, skill),
        "a removed skill is no longer selected"
    );
    tidy_after_removal(array, index);
    Ok(Edit::Changed(document.to_string()))
}

/// Removing the first element would otherwise leave its separating space behind.
fn tidy_after_removal(array: &mut Array, removed: usize) {
    let multiline = array.to_string().contains('\n');
    if removed != 0 || multiline {
        return;
    }
    if let Some(first) = array.get_mut(0) {
        first.decor_mut().set_prefix("");
    }
}

fn parse(text: &str) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|error| Error::Manifest(error.to_string()))
}

fn skills_array<'a>(document: &'a DocumentMut, source_id: &str) -> Option<&'a Array> {
    document
        .get("sources")?
        .get(source_id)?
        .get("skills")?
        .as_array()
}

fn skills_array_mut<'a>(document: &'a mut DocumentMut, source_id: &str) -> Result<&'a mut Array> {
    let source = document
        .get_mut("sources")
        .and_then(Item::as_table_like_mut)
        .and_then(|sources| sources.get_mut(source_id))
        .ok_or_else(|| Error::Manifest(format!("no source `{source_id}` in the manifest")))?;

    let skills = source
        .as_table_like_mut()
        .and_then(|table| table.get_mut("skills"))
        .ok_or_else(|| {
            Error::Manifest(format!(
                "source `{source_id}` omits `skills` and therefore already selects every skill"
            ))
        })?;

    match skills {
        Item::Value(Value::Array(array)) => Ok(array),
        _ => Err(Error::Manifest(format!(
            "source `{source_id}` has a `skills` that is not an array"
        ))),
    }
}

fn contains(array: &Array, skill: &str) -> bool {
    position(array, skill).is_some()
}

fn position(array: &Array, skill: &str) -> Option<usize> {
    array.iter().position(|value| value.as_str() == Some(skill))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"version = 1

# third-party skills
[sources.mp]
github = "mattpocock/skills"   # pinned upstream
ref = "main"
skills = ["handoff", "tdd"]

[sources.me]
path = "~/etc/ai/skills"
"#;

    fn changed(edit: Edit) -> String {
        match edit {
            Edit::Changed(text) => text,
            Edit::Unchanged => panic!("expected a change"),
        }
    }

    #[test]
    fn adding_preserves_comments_and_layout() {
        let text = changed(add_skill(MANIFEST, "mp", "grilling").unwrap());
        assert!(text.contains("# third-party skills"));
        assert!(text.contains("# pinned upstream"));
        assert!(text.contains(r#"skills = ["handoff", "tdd", "grilling"]"#));
        assert!(text.contains(r#"path = "~/etc/ai/skills""#));
    }

    #[test]
    fn removing_preserves_comments_and_layout() {
        let text = changed(remove_skill(MANIFEST, "mp", "handoff").unwrap());
        assert!(text.contains("# third-party skills"));
        assert!(text.contains(r#"skills = ["tdd"]"#));
    }

    #[test]
    fn adding_an_existing_selection_changes_nothing() {
        assert_eq!(add_skill(MANIFEST, "mp", "tdd").unwrap(), Edit::Unchanged);
    }

    #[test]
    fn removing_an_absent_selection_changes_nothing() {
        assert_eq!(
            remove_skill(MANIFEST, "mp", "absent").unwrap(),
            Edit::Unchanged
        );
    }

    #[test]
    fn a_source_without_skills_selects_everything() {
        assert!(selects_all(MANIFEST, "me").unwrap());
        assert!(!selects_all(MANIFEST, "mp").unwrap());
        assert!(
            add_skill(MANIFEST, "me", "x")
                .unwrap_err()
                .to_string()
                .contains("every skill")
        );
        assert!(
            remove_skill(MANIFEST, "me", "x")
                .unwrap_err()
                .to_string()
                .contains("every skill")
        );
    }

    #[test]
    fn an_unknown_source_id_is_an_error() {
        assert!(
            add_skill(MANIFEST, "nope", "x")
                .unwrap_err()
                .to_string()
                .contains("no source")
        );
    }

    #[test]
    fn edits_round_trip_through_the_manifest_parser() {
        let text = changed(add_skill(MANIFEST, "mp", "grilling").unwrap());
        let manifest = crate::manifest::Manifest::parse(&text).unwrap();
        assert!(manifest.sources["mp"].selects("grilling"));
    }

    mod properties {
        use super::*;
        use crate::manifest::Manifest;
        use proptest::prelude::*;
        use std::collections::BTreeSet;

        fn name() -> impl Strategy<Value = String> {
            "[a-z0-9]{1,5}(-[a-z0-9]{1,3})?"
        }

        /// The same selection written the ways people write a TOML array.
        fn manifest(skills: &[String], layout: u8) -> String {
            let quoted: Vec<String> = skills.iter().map(|skill| format!("\"{skill}\"")).collect();
            let array = match layout {
                0 => format!("skills = [{}]", quoted.join(", ")),
                1 => format!("skills=[{}]", quoted.join(",")),
                2 => format!("skills = [ {} ]  # chosen", quoted.join(" , ")),
                _ => {
                    let lines: String = quoted
                        .iter()
                        .map(|skill| format!("  {skill}, # keep\n"))
                        .collect();
                    format!("skills = [\n{lines}]")
                }
            };
            format!(
                "# header\nversion = 1\n\n[sources.mp] # upstream\ngithub = \"o/r\"\n{array}\n\n# local\n[sources.me]\npath = \"/srv/skills\"\n"
            )
        }

        fn selected(text: &str) -> Vec<String> {
            Manifest::parse(text).unwrap().sources["mp"]
                .skills
                .clone()
                .unwrap()
        }

        fn unrelated_lines(text: &str) -> Vec<&str> {
            text.lines()
                .filter(|line| {
                    !line.contains('"') || line.contains("github") || line.contains("path")
                })
                .filter(|line| !line.starts_with("skills") && *line != "]")
                .collect()
        }

        proptest! {
            /// Goal: `add` and `remove` change the one selection asked for
            /// and nothing else, however the array is laid out.
            /// Method: the manifest reader is the oracle for what is
            /// selected, and add followed by remove restores the selection.
            #[test]
            fn an_edit_changes_exactly_one_selection(
                skills in proptest::collection::btree_set(name(), 0..5),
                added in name(),
                layout in 0..4u8,
            ) {
                let skills: Vec<String> = skills.into_iter().collect();
                let text = manifest(&skills, layout);
                prop_assert_eq!(selected(&text), skills.clone());

                match add_skill(&text, "mp", &added).unwrap() {
                    Edit::Unchanged => prop_assert!(skills.contains(&added)),
                    Edit::Changed(next) => {
                        prop_assert!(!skills.contains(&added));
                        let mut expected = skills.clone();
                        expected.push(added.clone());
                        prop_assert_eq!(selected(&next), expected);
                        prop_assert_eq!(unrelated_lines(&next), unrelated_lines(&text));
                        prop_assert_eq!(add_skill(&next, "mp", &added).unwrap(), Edit::Unchanged);

                        let Edit::Changed(back) = remove_skill(&next, "mp", &added).unwrap() else {
                            return Err(TestCaseError::fail("remove did nothing"));
                        };
                        prop_assert_eq!(selected(&back), skills.clone());
                        prop_assert_eq!(unrelated_lines(&back), unrelated_lines(&text));
                    }
                }

                for skill in &skills {
                    let Edit::Changed(next) = remove_skill(&text, "mp", skill).unwrap() else {
                        return Err(TestCaseError::fail("remove did nothing"));
                    };
                    let expected: BTreeSet<&String> = skills.iter().filter(|s| *s != skill).collect();
                    let found = selected(&next);
                    prop_assert_eq!(found.iter().collect::<BTreeSet<_>>(), expected);
                    prop_assert_eq!(unrelated_lines(&next), unrelated_lines(&text));
                }
            }
        }
    }
}
