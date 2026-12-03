# `.git` entries are never skill content

Reading a skill's file tree skips any entry named `.git`, at any depth — the
directory of a repository, or the file a worktree or submodule keeps in its
place. It is not hashed, stored, or deployed.

A local-path source may point at a directory that is itself a repository, or
keep each skill in its own. Without the rule, `apply` copied the whole object
database into every generation, and the skill's content digest changed with
every commit, fetch, or `git gc` although no file of the skill had.

## Considered Options

Skipping every dot-entry would also drop files a skill may mean to ship, such
as `.gitignore` templates or dot-directories of bundled tooling. Honouring
`.gitignore` would make the digest depend on rules outside the tree and on a
git client being present for local sources.

Skipping `.git` only for local-path sources would leave two definitions of a
skill's content. One rule for every transport keeps the digest of a skill a
function of the skill alone.

## Consequences

This narrows what ADR-0010 and ADR-0012 treat as inside a skill; the canonical
stream and its format marker are unchanged. Content fetched by the git
transport never held a `.git` entry, so its digests are unaffected. A
well-known archive that shipped one hashes differently now: `verify` reports
its store entry, and `update` re-locks it.
