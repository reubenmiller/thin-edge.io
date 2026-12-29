---
name: tedge-release
description: Roll out a thin-edge.io release. Optionally triggers the thin-edge.io release itself (version bump PR, tag, docs snapshot, GitHub release), then updates every community project (container bundle, demo container, rugix image, standalone, actia, meta-tedge, homebrew, website) and runs the community-testing suite, tracking each step in a public GitHub issue. Use when asked to "do a release", "release thin-edge.io", "update the community projects" or "roll out version X.Y.Z".
---

Roll out a thin-edge.io release across the thin-edge GitHub organization,
recording every step in a **tracking issue** so the team can follow along.

The process has four phases:

0. **Setup**: resolve the version, open or reuse the tracking issue.
1. **Core release** (optional): run the thin-edge.io release flow from
   [`docs/internal/RELEASE.md`](../../../docs/internal/RELEASE.md).
2. **Community projects**: update each project in [`projects.md`](./projects.md).
3. **Verification**: run [community-testing](https://github.com/thin-edge/community-testing/actions/workflows/test.yaml)
   and triage failures.

## Input

```
/tedge-release [--release patch|minor|major] [--version X.Y.Z] [--only a,b] [--skip a,b] [--issue N]
```

- `--release <bump>`: run phase 1 first with that bump. Omit it to skip phase 1
  (the release was already done by hand).
- `--version X.Y.Z`: the version to roll out.
  Defaults to the latest published release (`gh release view -R thin-edge/thin-edge.io --json tagName`).
  Ignored with `--release`, where the version comes from the bump PR.
- `--only` / `--skip`: limit phase 2 to some projects (names as headed in `projects.md`).
  Phase 3 still runs unless `--skip community-testing`.
- `--issue N`: resume using an existing tracking issue.
  The version comes from the issue title, not from the latest published release,
  which is still the previous version while phase 1 is running.
  If the title still says `X.Y.Z (pending)`, read it from the bump PR (see Phase 1).
  Phase 1 resumes if the issue has a "Core release" section with unchecked items,
  whether or not `--release` is given.

If no arguments are given, ask whether the thin-edge.io release itself still needs to be triggered.

## Ground rules

- **Everything here is outward-facing** (workflow dispatches, tags, PRs, merges, issue comments).
  Before each phase, show the concrete list of actions for that phase
  and get one explicit go-ahead from the user. That go-ahead covers merging the rollout's own
  version-bump PRs once their checks pass (see Phase 2); any other merge or push to a
  default branch needs a go-ahead naming it.
- **The tracking issue is the record.** Update it after every step, not at the end.
  Someone reading only the issue must be able to tell what has been done, what is running, and what failed.
- **Resumable.** Each step checks whether it is already done (tag exists, version already bumped,
  PR already open) and records "already done" instead of repeating it.
  Re-running the skill with `--issue N` continues from the first unchecked item.
- **Never poll in a tight loop.** Wait for workflows with `gh run watch <id> -R <repo> --exit-status`
  run in the background, and do independent steps meanwhile.
- **Clones go in the scratchpad**, one fresh directory per repo
  (`git clone --filter=blob:none https://github.com/thin-edge/<repo>`), never inside this checkout.
- **Commits** in thin-edge.io need `Signed-off-by` (`git commit -s`) and conventional-commit messages.
  Follow each community repo's existing commit style.
- **PR text**: one line per paragraph (GitHub renders line breaks), no auto-close keywords.
- If a step fails, record it in the issue with the run link and the error,
  then carry on with the independent steps; do not stop the whole rollout for one project.

## Phase 0: setup

1. Check `gh auth status` and that `just` is installed (`gsed` too on macOS, for tedge-actia-tgur).
2. Resolve `VERSION` (see Input). With `--release`, use the placeholder `X.Y.Z (pending)`
   until the bump PR shows the real version, then retitle the issue.
3. Find or create the tracking issue in `thin-edge/thin-edge.io`:
   - Reuse `--issue N`, or an open issue titled `Release $VERSION rollout`
     (`gh issue list -R thin-edge/thin-edge.io --search "Release $VERSION rollout in:title" --state open`).
   - Otherwise create it from the template below, with one checklist item per phase-1 step (if any),
     per project in `projects.md` (minus `--skip`/`--only`), and for community-testing.
   - Give the user the issue link.

Tracking issue template:

```markdown
Rollout of thin-edge.io [$VERSION](https://github.com/thin-edge/thin-edge.io/releases/tag/$VERSION), driven by the `tedge-release` skill (`.agents/skills/tedge-release`). Each item links the PR, tag or workflow run that completed it.

### Core release
- [ ] Release workflow triggered (bump: patch)
- [ ] Version bump PR merged
- [ ] Tag created and build-workflow succeeded
- [ ] tedge-docs snapshot PR merged
- [ ] GitHub release published (changelog reviewed)

### Community projects
- [ ] tedge-container-bundle
- [ ] tedge-demo-container
- [ ] tedge-rugix-image
- [ ] tedge-standalone
- [ ] tedge-actia-tgur
- [ ] meta-tedge
- [ ] homebrew-tedge
- [ ] thin-edge.io-website

### Verification
- [ ] community-testing

### Log
<!-- one line per notable event: time (UTC), what happened, link -->
```

Leave out the "Core release" section when phase 1 is skipped.

**Updating the issue**: read the body (`gh issue view N --json body`), tick the item
and append ` → <link>` (or ` → already up to date`, ` → ❌ <short reason> <link>`),
add a line under `### Log`, and write it back with `gh issue edit N --body-file <file>`.
Post a comment (`gh issue comment`) only for things a watcher should be notified of:
a failure needing a human, a PR waiting for review, or the final summary.

## Phase 1: core release (optional)

Follows [`docs/internal/RELEASE.md`](../../../docs/internal/RELEASE.md).
Run only with `--release`, or when resuming an issue whose "Core release" items are not all ticked.

1. **Trigger**: skip this step if the issue already has "Release workflow triggered" ticked,
   because a second run would open another version bump.
   Otherwise run `gh workflow run -R thin-edge/thin-edge.io release.yml -f bump=<bump>`
   and tick the item straight away.
   Watch the run; when it succeeds, find the PR it opened
   (`gh pr list -R thin-edge/thin-edge.io --search "<bump> version bump in:title" --state open`).
   Read `Cargo.toml`'s `workspace.package.version` on the PR branch to get `VERSION`;
   retitle the issue.
2. **Bump PR**: link it in the issue and comment asking for a reviewer.
   A maintainer reviews and merges it; do not approve it yourself.
   Wait (ask the user to tell you when it is merged, or check `gh pr view <n> --json state`
   when they come back) rather than polling.
3. **Tag and build**: after the merge, the `autotag` workflow tags `$VERSION`,
   which triggers `build-workflow.yml` on the tag.
   Find that run (`gh run list -R thin-edge/thin-edge.io -w build-workflow.yml --branch $VERSION`)
   and watch it. It creates the draft release, publishes and promotes Cloudsmith packages,
   pushes the container images, and opens the tedge-docs snapshot PR.
4. **Docs snapshot**: find the PR in `thin-edge/tedge-docs` titled `create snapshot for version $VERSION`; link it and ask for it to be reviewed and merged.
5. **Release notes**: link the draft release. Offer a short summary of the changelog
   (from `gh release view $VERSION --json body`) to help the reviewer,
   but publishing the release is the user's step. Wait for them to confirm it is published.

## Phase 2: community projects

Precondition: all three must pass; if any fails, record it and stop phase 2.

```sh
# GitHub release is published (not a draft)
gh release view "$VERSION" -R thin-edge/thin-edge.io --json isDraft --jq '.isDraft'   # false

# Cloudsmith release channel serves $VERSION as latest
curl -s "https://dl.cloudsmith.io/public/thinedge/tedge-release/raw/names/tedge-arm64/versions/latest/tedge.tar.gz" \
  -o /dev/null --write-out '%{redirect_url}' | rev | cut -d/ -f2 | rev                  # $VERSION

# Container image exists
TOKEN=$(curl -s "https://ghcr.io/token?scope=repository:thin-edge/tedge:pull" | jq -r .token)
curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" \
  -H 'Accept: application/vnd.oci.image.index.v1+json' \
  "https://ghcr.io/v2/thin-edge/tedge/manifests/$VERSION"                                # 200
```

Then work through [`projects.md`](./projects.md) in order.
For each project:

1. **Check** whether it is already on `$VERSION` (the "Done when" condition) and skip if so.
2. **Act** as described there. For tag-based releases, check the default branch's latest
   CI run is green before tagging; if not, report it instead of tagging.
3. **Watch** the workflow the action triggered (find it with `gh run list -R <repo> --limit 5`
   filtered by the tag or `workflow_dispatch` event), in the background.
4. **Record** the result in the issue.

Projects that only need a dispatch or a tag can be started together;
wait on their runs in parallel rather than one after another.

**Merging the rollout's own PRs** (container bundle, website, meta-tedge updater PRs):
these are mechanical version bumps, so once the user has given the phase-2 go-ahead,
merge each one as soon as its required checks pass, without waiting for a review:

- Repos with a merge queue (e.g. tedge-container-bundle) don't allow GitHub auto-merge.
  Run a background job: `gh run watch <pr-run> --exit-status`, then `gh pr merge <n>` (adds it to the queue),
  then wait for the PR state to leave `OPEN`.
- Other repos (e.g. thin-edge.io-website, which has no branch protection):
  background `gh pr checks <n> --watch`, then `gh pr merge <n> --merge`.
- meta-tedge: its builds only start when a maintainer comments `/test`,
  so passing checks alone do not mean that the PR was built.
  Follow the steps in `projects.md`, then `gh pr merge <n> --merge`.
- Never merge a PR whose checks failed; record the failure in the issue and leave it for a human.
- Do not turn on repository settings (such as allow auto-merge) to make this easier.

## Phase 3: community-testing

Run after the phase-2 releases have finished, so the tests see the new versions.

1. `gh workflow run -R thin-edge/community-testing test.yaml`, find the run, watch it in the background.
2. On success: tick the item, done.
3. On failure, for each failed job:
   - The job log has the downstream run: `Triggered run: <url> (status=..., conclusion=...)`
     (`gh run view <id> -R thin-edge/community-testing --log-failed | grep 'Triggered run'`).
     That log is only served once the whole run has completed; to triage earlier,
     list the project's own runs (`gh run list -R <repo> -w <workflow> -L 4`).
   - Check that history first: if the downstream test failed the same way on its previous runs,
     before this release, it is a **pre-existing failure**. Record it with the date it started
     and skip the rerun.
   - Rerun the failed jobs once: `gh run rerun <id> -R thin-edge/community-testing --failed`.
   - A job that passes on rerun is **flaky**: record it as such with both run links.
   - A job that fails again is a **real failure**: open the downstream run's failed log
     (`gh run view <downstream-id> -R <repo> --log-failed`), find the failing test,
     and record a one-line diagnosis. Say whether it looks related to the new release
     (e.g. a tedge behavior change) or not (infrastructure, Cumulocity tenant, timeout).
4. Record a table in the issue log (project | result | run | note)
   and comment on the issue if any real failure remains.
   Do not open fix PRs from this skill; offer them to the user as follow-ups.

## Finish

When every item is ticked or marked failed:

- Post a summary comment on the tracking issue: what shipped (with links), what failed, what is waiting on review.
- Close the issue (`gh issue close N --reason completed`) once every project is released.
  Pre-existing community-testing failures do not keep it open:
  they are recorded in the issue and tracked as their own fixes in those repos.
  Leave it open only while a release step is still unfinished (e.g. a PR awaiting review).
- Give the user the same summary, with the issue link.
