## Agent skills

### Issue tracker

Issues and specs are local markdown files under `.scratch/<feature>/`. See `docs/agents/issue-tracker.md`.

### Closing GitHub issues

Close every GitHub issue whose acceptance criteria are implemented and confirmed as part of the same delivery:

1. Put `Closes #N` in the PR body before merging, once per resolved issue. For a commit landing directly on the default branch, put `Closes #N` in its commit message instead. A bare `#N`, `(#N)`, or `issue #N` only references the issue and leaves it open.
2. After the work lands on the default branch, verify each issue with `gh issue view N --json state,closedAt`. If GitHub did not close it automatically, comment with the resolution evidence (commits or release and validation performed), then run `gh issue close N --reason completed`.
3. Keep partially completed issues open and record the remaining acceptance criteria or follow-up issue in a comment.

A confirmed resolution is not fully delivered until its issue is closed or the user explicitly asks to leave it open.

### Triage labels

Default five-role vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Versioning

Every merge to `main` cuts a new version with `deploy/cut-release.sh`; no two builds share a number. A release ends by fast-forwarding the owner's checkout, `~/src/pingmesh`. See `docs/agents/versioning.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Asking the user questions

Put every question to the user through the `AskUserQuestion` tool, not as
prose they have to answer by typing. This applies to each round of a
multi-round interview, not just the first: re-check before sending any
message that ends in questions.

Write each question so it stands alone. The user may see only the tool's
dialog, without the surrounding message, so a question must name the thing
it is about and carry the context needed to answer it. Put the recommended
option first and mark it `(Recommended)`.

The tool takes at most four questions per call. With more, make several
calls in sequence rather than dropping questions or falling back to prose.
