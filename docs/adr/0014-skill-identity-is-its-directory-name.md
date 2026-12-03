# A skill is any directory with a `SKILL.md`, named for that directory

Replaces ADR-0008. That record named every skill for its directory without
exception, which named a repository that is itself one skill after the
temporary directory it was fetched into, and said nothing about two
directories sharing a name. Its other decisions carry over below.

Skills are found by walking a source for directories containing a `SKILL.md`,
with an optional per-source `dir = "skills"` in the manifest to narrow the
walk. The `<skill>` half of `<source-id>-<skill>` is the **directory name**,
not the frontmatter `name:`.

Source layouts genuinely differ — `skills/<name>/SKILL.md` in one upstream, a
tarball root in another — so a hardcoded search order would need maintenance
every time a convention shifts. The directory name is what every source's
README advertises and what a human would type into the manifest's
`skills = [...]` filter.

Two rules complete it:

- **A skill at the root of a git or github source is named for the
  repository**: the last path segment of the source URL, without `.git`. The
  directory a repository is fetched into is ours, not upstream's. A root
  reached through `dir` keeps that directory's name, a local-path source keeps
  the name of the directory it points at, and a well-known archive is named by
  its index entry.
- **A name is unique within a source.** Two directories with one name, or one
  name listed twice in a well-known index, are reported and neither is
  deployed.

## Considered Options

Naming a root-level skill from its frontmatter `name:` would make identity
depend on file content for one layout only, and the two names are known to
disagree. Rejecting root-level skills outright would exclude single-skill
repositories, a common layout.

Qualifying a duplicate with its parent directory (`a-tdd`, `b-tdd`) would
rename a skill whenever upstream reorganizes. Deploying the first one found
would depend on directory walk order.

## Consequences

The two candidate names can disagree, which the harness probes confirmed
happens. The frontmatter `name:` is recorded as `sm-upstream-name` in the
generated frontmatter and as `upstream_name` in the lock, then discarded — it
is the only thing the namespacing rewrite destroys.

A repository name outside the skill-name shape (`My_Skill`, `skills.v2`) is
reported and skipped like any such directory; the tool does not rewrite it.
A skill at a source root has an empty `path` in the lock.
