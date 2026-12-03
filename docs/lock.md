# Lock

The committed lock is deterministic TOML at
`$XDG_CONFIG_HOME/skill-manager/skills.lock`, beside the manifest.

```toml
version = 1

[sources.mp]
kind = "github"
url = "https://github.com/mattpocock/skills.git"
ref = "main"

[sources.mp.skills.handoff]
path = "skills/handoff"
upstream_name = "handoff"
coordinate = "git:<commit-sha>"
digest = "sha256:<content-digest>"
```

Remote source identity is recorded once under its source ID; `kind` is `git`,
`github`, or `well_known`, and any other value is an error. A skill at the
root of a git or github source has an empty `path` (ADR-0016). Resolution is stored
per skill because a structurally invalid update may retain that skill's last
valid coordinate while sibling skills advance. Keys are serialized in
deterministic source ID and skill order. No timestamps are written.

Local-path sources have no lock entries: `apply` reads them directly from
their working trees. They are still first-class provenance records in
`skill-manager info`, derived from the manifest and current source content.
Their configured path is reported as `sm-source-url`, their semantic content
digest as `sm-upstream-coordinate`, and `info` may additionally show the
resolved absolute path.
