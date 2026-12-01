# Writing release notes

`docs/releases/<version>.md` is Stubb's changelog: the GitHub Release's
text for each version. Every file has the same shape, so the changelog
reads as one. Ahab's release notes follow the same shape.

## Shape

```markdown
<One sentence: what this release is about, for someone building on Stubb.>

## Highlights

- **<Name>.** <One or two sentences: what a host can do now, with the API that does it.>

## Changes

- <One line per smaller change a host can see.>

## Fixes

- <One line per bug fixed, said as the behaviour that is now right.>

## Upgrading

- <Only what a host has to know or do.>

[Full changelog · v<previous>...v<version>](https://github.com/spelvia/stubb/compare/v<previous>...v<version>)
```

- Only these sections, in this order; leave out one with nothing in it.
  A first release (`0.1.0-rc.1`, a first stable `x.y.0`) may add
  `## Install` and `## Known limits` after Upgrading. The last line is the
  full changelog link. `crates/stubb/tests/release_notes.rs` checks the
  headings.
- No title: the version is the release's name.

## What goes in

- What a host notices: new and changed API (`Session::skills`,
  `ToolDetail::Skill`), per provider when providers differ. Not how it is
  built inside.
- A release candidate: what changed since the previous candidate. A stable
  release: everything since the previous stable release, its candidates
  folded together.
- **Upgrading** always lists, when there are any: renamed or moved API
  (a table `old | new` when there are several), behaviour a host has to
  handle differently, the event JSON format (`EVENT_FORMAT`), the Rust
  version, and Cargo features. Say "only additions" when that is all.
- Point to the README and docs.rs for how-to; do not repeat them.

## How it reads

- Short: a release candidate stays under about 250 words, not counting an
  Upgrading table. At most five Highlights; every other bullet is one or
  two lines.
- Present tense, plain English, no "we". API, commands and settings in
  backticks.
- One idea per bullet; providers as a short list inside a Highlight only
  when they differ.
