---
name: release
description: Cut a release commit for ig — bump Cargo.toml and write the `release: X.Y.Z` commit whose body justifies the semver choice against the CLI contract. Stops before tagging. Usage: /release [X.Y.Z]
disable-model-invocation: true
---

Prepare a release commit. `$ARGUMENTS` may name the target version; if it is
empty, work out the right version yourself and confirm it before committing.

Do **not** create or push a tag. Pushing `vX.Y.Z` triggers
`.github/workflows/release.yml`, and that is the maintainer's call. End by
telling them the exact tag command to run.

## 1. Establish what changed

```sh
git describe --tags --abbrev=0        # last release tag
git log --oneline $(git describe --tags --abbrev=0)..HEAD
```

Read the full bodies, not just the subjects — the semver decision comes from
what the changes did to the CLI surface, and the bodies are where that is
explained.

## 2. Pick the version against the contract

`docs/CONTRACT.md` defines what is a promise: flags, subcommand names, exit
codes, and the JSON shapes. `detail` strings, `backend` strings, and error
messages are human-facing and changing them is not a breaking change.

- **Major** — a flag or subcommand removed, an exit code or JSON field changed
  meaning, a documented default changed.
- **Minor** — new flags, new subcommands, new JSON fields, new backend kinds.
- **Patch** — fixes and internals that leave the surface intact.

Pre-1.0, this repo still uses the same reasoning; say so explicitly in the body
when a breaking change lands as a minor bump.

Check whether `docs/CONTRACT.md` and `.claude/skills/ig/SKILL.md` actually
reflect the surface as it now stands. If a change slipped through without
updating them, fix that in this commit rather than shipping a contract doc that
lies.

## 3. Bump and commit

Edit `version` in `Cargo.toml`, then:

```sh
cargo build            # refresh Cargo.lock's own `ig` entry
cargo fmt --check && cargo test && cargo clippy --all-targets --all-features -- -D warnings
```

The release workflow refuses to build if the tag does not equal the
`Cargo.toml` version, so `Cargo.lock` must be staged alongside it.

Commit as `release: X.Y.Z`. The body justifies the version against the contract
and lists what a user gets — same rationale-first register as every other commit
here. For example:

```
release: 0.4.0

Minor rather than patch: `port expose` gained `--routes`, which is an addition
to the surface, and `ig status --format json` grew a `remaps` array. Nothing
was removed and no exit code changed meaning, so a caller written against
0.3.x keeps working.
```

## 4. Hand off

Report the version, the commit SHA, and the tag command for them to run:

```sh
git push && git tag vX.Y.Z -m X.Y.Z && git push origin vX.Y.Z
```

Mention that the workflow builds all three targets before publishing anything,
so a single failed target publishes no release at all.
