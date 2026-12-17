# Release notes: design and writing guide

A release's notes live in `docs/releases/v<version>.md`. They are the full notes linked from the
roadmap and the launcher, and the release workflow puts them at the top of the GitHub Release
body. The [0.5.10 notes](v0.5.10.md) are the reference for the current design.

The notes should be quick to scan, easy to read straight through, and clear about who each
change is for. The layout below does that with headings, a contents table and a few GitHub
callouts. Don't add decoration beyond them.

## Page structure

1. **Title line.** `# <version> "<Release name>"` on the very first line, e.g.
   `# 0.5.10 "Clean Exit"`. The quoted name is what the release workflow uses for the GitHub
   release title. Keep the straight double quotes, put nothing after them, and keep the name to
   60 characters.
2. **Lead.** One short paragraph. Open with a bold sentence that names the release's theme, then
   say in plain terms what players and admins will notice most. It is the overview, not the
   place for every detail.
3. **Credit callout.** Directly after the lead, thank code or feature contributors by their
   GitHub name in a `> [!TIP]` block, linking their profile and, where there is one, the pull
   request. If there is no individual contributor, thank players who sent reports and logs
   when that fits the release; otherwise leave the callout out.
4. **In this release table.** `## In this release`, followed by a two-column table with the
   headings `Section` and `In short`. Link each top-level section below, in the order it appears,
   and give it a one-line description. This is both the contents and the summary.
5. **Sections.** Player-facing changes grouped by subject, then **Game options** where there are
   any, then **For server admins**, and finally **Updating to <version>**. Leave out any section
   with nothing to say rather than padding it.
6. **Updating.** Close with what each kind of reader must do. The release workflow adds its own
   **Verify your download** section below the notes; don't write that section here.

The title's first line is stripped from the published release body, so don't repeat it in the
body. In-page links are relative fragments such as `#game-options`; links to other documentation
must be full GitHub URLs (see [Links](#links)).

## Headings and sections

- Use `##` for the main sections. Reuse the names that fit the content: **Joining and inviting**,
  **Quitting and crashes**, **Fair play**, **Game options**, **For server admins**, and
  **Updating to <version>**. A new subject gets a short noun-phrase heading of its own.
- Use `###` to split a long section by subject or status, for example **Clean exits** and
  **The overlay and crash logging** under **Quitting and crashes**, or **Out of Beta** and
  **New: ...** under **Game options**. Don't go deeper than three heading levels.
- Section headings should tell a reader what the section is about without needing the table.
  Don't put "miscellaneous", "other fixes" or "various" sections in the notes.
- The **Updating to <version>** heading always ends in the version number. Its anchor is
  generated from that heading; for example, `#updating-to-0510` for 0.5.10.

## Writing entries

- One bullet is one change. Start with a bold sentence that gives the outcome: **A normal exit
  now tells the server.** Then say what changed for whom, any limits or exceptions, and the
  detail needed to understand it. Keep a bullet to a short paragraph.
- Write what is true now, in the present tense: "A normal exit now tells the server", not "We
  changed the exit handler". Leave out internal names unless they help a reader recognise a
  setting, file or message in the game.
- Say who sees the change and what stays the same. "Only your view changes." "Mercs keep their
  usual movement." "Controllers are left as they are." Say when an option is off, recommended or
  on by default, where to change it, and when it takes effect.
- Put a prerequisite close to the item it affects: "The Co-op invitation fix needs 0.5.10 on the
  server." Say when a change is report-only or has another standing limit.
- Put server-only consequences in **For server admins**. They can use field names, check names,
  SQLite details and compatibility rules; player-facing sections shouldn't need them.
- Use `code` for identifiers, settings and values (`ExitProcess`, `how = "closing"`), *italics*
  for exact text shown by the game or written to the log, and bold for the lead and for UI
  labels such as **Settings › Game**.
- Use `›` for the launcher's menu path: **Settings › Game**. Keep option names exactly as the
  launcher shows them.

### Game options

Give every option its own complete answer: its name, what it does, who it applies to, what stays
unchanged, its default, where to change it, when it takes effect, and any supported builds or
platforms. Name the option exactly as it appears in **Settings › Game**.

- Put options graduating out of Beta under `### Out of Beta`, with a short paragraph about the
  defaults, the update prompt and when the changes apply.
- Give a new option its own `### New: <Option name> (thanks to <Handle>)` heading. Mention it in
  the top credit callout too. If the update asks about it once, say so, along with whether it is
  off unless the player chooses it.

## Credit and history

- **Code and feature contributors:** thank them at the top in the `[!TIP]` callout and in the
  heading of the option or fix they wrote. Link their GitHub profile and, where possible, the
  pull request or issue. Say what they wrote.
- **Player reports:** credit reporters by their in-game name where they are known and public,
  as earlier notes have done ("thanks to Oni's report"). If there are several, thank them
  together in the callout and keep named credits by the item they helped with.
- Credit the result, not the development route. Don't narrate that something was reimplemented,
  moved from another project or delivered another way: that belongs in review history, not the
  release notes. Say who wrote the fix and what it does for players.
- Keep every credit when editing or shortening a note. Don't turn a named credit into an
  anonymous "thanks to everyone".

## Alerts and links

GitHub's alert blockquotes are the only special blocks in the notes. Use them for the job each
name describes, with a blank line before and after:

- `> [!TIP]` for a thank-you or a useful pointer. The release's credit callout uses this.
- `> [!NOTE]` for a standing scope reminder, such as "All checks are report only".
- `> [!IMPORTANT]` for something the reader must know or act on, such as the server and client
  versions that work together.

Use at most one of each kind per release, and only when the point would be missed in an ordinary
bullet. Don't use alerts for decoration, raw HTML, screenshots or custom styling.

## Links

The notes appear both in this repository and in the GitHub Release body, which has no repository
path around it. **Link to another file in this repository with an absolute URL**, for example:

`[operations.md](https://github.com/JDevWebb/5th-echelon-enhanced/blob/main/docs/operations.md)`

Use the path on `main` unless the note is about another release. Links between sections of the
same note are relative fragments (`[Game options](#game-options)`). Link contributor names to
their GitHub profiles and name PRs or issues with `[PR #123](...)`.

## In-app What's new and the features list

The release notes are the long version. The launcher's **What's new** window is the short one:

- Add or update the release in `launcher/src/whats_new.rs` (`RELEASES`, newest first). New
  releases have at least one `new` item. Keep the title, option names and credit consistent
  with `docs/releases/v<version>.md`; the What's new text should be shorter and should not
  introduce a detail that isn't in the notes.
- `thanks` on a `Release` is only for players who sent reports, shown as "sent reports from the
  launcher". Put a code or feature contributor's credit in the relevant `new` item's text (as
  0.5.10 does), not in `thanks`.
- When a release adds a user-facing feature or game option, add it to the living list in
  `docs/features.md` with the same name and credit.
- Keep the section wording aligned with the notes: a What's new item whose text says what
  changed and who wrote it, not how it was implemented.

## Checklist before release

- [ ] Title is `# <version> "<Release name>"` on line 1, with the name in straight quotes and
      nothing after it.
- [ ] The lead is one short paragraph, opens in bold, and names the main changes in plain terms.
- [ ] Every code or feature contributor is credited, named and linked at the top and beside the
      work; report credits are kept. No credit says "reimplemented" or describes another
      delivery route.
- [ ] **In this release** lists every top-level section, in the same order, with working
      anchors and a one-line description.
- [ ] Each bullet starts with a bold outcome, one change per bullet, and says who it affects,
      its default and what stays unchanged where those matter.
- [ ] Every option gives its name, effect, default, where and when to change it, and supported
      builds where limited.
- [ ] Server-only details are in **For server admins** with their prerequisite versions.
- [ ] Links to other repository files are absolute GitHub URLs; in-note links are fragment
      anchors.
- [ ] The page renders cleanly as GitHub-flavoured Markdown (tables, alerts and links checked).
- [ ] If What's new or the features list changed, it uses the same names and credit and
      is tested: `cargo fmt --all --check` and
      `cargo test --locked -p launcher whats_new`.
- [ ] `release.toml`'s version is untouched by a release-notes change.

## Template

```markdown
# 0.6.0 "Release name"

**The release's theme in one sentence.** What players and admins will notice most, in one or
two more plain sentences, including any new option and its contributor.

> [!TIP]
> **Thank you to [Handle](https://github.com/handle), who wrote the new thing
> ([PR #123](https://github.com/JDevWebb/5th-echelon-enhanced/pull/123)).** Thanks also to the
> players who sent reports and logs.

## In this release

| Section | In short |
|:--|:--|
| **[A player-facing section](#a-player-facing-section)** | One line on what changed. |
| **[Game options](#game-options)** | One line on the new or changed options. |
| **[For server admins](#for-server-admins)** | One line on server-only changes. |
| **[Updating to 0.6.0](#updating-to-060)** | What each kind of reader needs to do. |

## A player-facing section

- **What now happens.** Who it affects, what it leaves unchanged and any limit that matters.

### A subgroup when the section needs one

- **Another change.** The detail that helps a player understand it.

## Game options

### Out of Beta

A short note on which options graduated, their defaults, where to change them and when they
take effect.

- **Option name.** What it does, who it applies to, and what stays unchanged.

### New: Option name (thanks to Handle)

What it does, its default, where and when to change it, and the verified builds or platforms
it supports.

## For server admins

- **The server-side change.** The operator-visible effect, with field or check names and any
  minimum server version.

## Updating to 0.6.0

- **Players:** what the launcher does and what the update asks them about.
- **Servers of your own:** what to do, and what happens automatically.

> [!IMPORTANT]
> The versions that work together, or the other thing the reader must know.
```
