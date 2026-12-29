# Community projects updated after a thin-edge.io release

This is the list the `tedge-release` skill works through.
Add, remove or change a project here, not in `SKILL.md`.
Steps run in the order listed.

`$VERSION` is the thin-edge.io version being rolled out (e.g. `2.1.1`).
Clone repositories into a fresh directory under the scratchpad,
never into the thin-edge.io checkout.

## 1. tedge-container-bundle

- Repo: https://github.com/thin-edge/tedge-container-bundle (default branch `main`)
- Pins the tedge image, so it needs a PR before it can be released.
- Steps:
  1. Create branch `feat-update-to-$VERSION`.
     Set `ARG TEDGE_TAG=$VERSION` in `Dockerfile`
     and the `TEDGE_TAG` default in `justfile`.
     Open a PR titled `feat: update to tedge $VERSION`
     (previous example: thin-edge/tedge-container-bundle#111).
  2. Wait for the PR checks; merge once green (see "Merging the rollout's own PRs" in `SKILL.md`).
  3. Release: on an up-to-date `main`, run `just release`
     (pushes a date-based tag such as `20261208.1015`, which triggers the `Publish` workflow).
- Done when: the `Publish` run for the new tag succeeded.

## 2. tedge-demo-container

- Repo: https://github.com/thin-edge/tedge-demo-container (default branch `main`)
- Installs tedge from the `release` channel at build time, so no file change is needed.
- Release: `just release` (date-based tag, triggers the `Publish` workflow).
- The workflow does not create a GitHub release; create one by hand (no assets).
  Generate notes with
  `gh api repos/thin-edge/tedge-demo-container/releases/generate-notes -f tag_name=<tag> -f previous_tag_name=<previous tag>`,
  insert `* feat: update to thin-edge.io [$VERSION](https://github.com/thin-edge/thin-edge.io/releases/tag/$VERSION)`
  as the first bullet, and run `gh release create <tag> --title <tag> --notes ... --verify-tag --latest`.
- Done when: the `Publish` run for the new tag succeeded and the GitHub release exists.

## 3. tedge-rugix-image

- Repo: https://github.com/thin-edge/tedge-rugix-image (default branch `main`)
- Release: `just release` (date-based tag, triggers the `Bake Image` workflow).
- The bake creates a **draft** GitHub release (shown as `untagged-...` until published).
  Check it has the same asset names as the previous release (version string aside, 24 assets),
  then publish it with `gh release edit <tag> --draft=false --latest`.
  Publishing triggers the `Deploy to Cumulocity` workflow (`cd.yml`); watch that run too.
- Done when: the release is published and the `Deploy to Cumulocity` run succeeded.

## 4. tedge-standalone

- Repo: https://github.com/thin-edge/tedge-standalone (default branch `main`)
- Tags follow `<tedge version>-<build>`, e.g. `2.1.0-1`.
  Do **not** use `just release`:
  its recipe bumps plain `MAJOR.MINOR.PATCH` and cannot parse the `-<build>` suffix,
  so it would push the wrong tag.
- Release: create and push an annotated tag `$VERSION-1`
  (or `$VERSION-<n+1>` if `$VERSION-<n>` already exists).
  The tag triggers the `build` workflow, which bundles the latest `release` channel binaries.
  On a tag push the workflow creates the GitHub release as a **draft**.
  Once the run succeeds, check the draft has the same set of assets as the previous release
  (12 tarballs: amd64, arm64, armel, armhf, i386, riscv64, each with and without UPX),
  then publish it: `gh release edit $VERSION-<n> -R thin-edge/tedge-standalone --draft=false --latest`.
- Done when: the `build` run for the tag succeeded and the GitHub release `$VERSION-<n>` is published.

## 5. tedge-actia-tgur

- Repo: https://github.com/thin-edge/tedge-actia-tgur (default branch `main`)
- Release: `just release`, which runs `scripts/admin.sh update`.
  It reads the latest version from the Cloudsmith `release` channel,
  rewrites `VERSION=` in `scripts/install.sh`
  and **commits and pushes directly to `main`**.
  On macOS it needs GNU sed (`gsed`), otherwise `sed -i` fails.
- Done when: `scripts/install.sh` on `main` has `VERSION="$VERSION"`.

## 6. meta-tedge (Yocto layer)

- Repo: https://github.com/thin-edge/meta-tedge (default branch `scarthgap`)
- Release: `gh workflow run -R thin-edge/meta-tedge check_updates.yaml`.
  It dispatches the `update` workflow on each Yocto branch listed in its matrix
  (currently `scarthgap` and `wrynose`; other branches such as `kirkstone` are not updated).
  It also runs nightly at 03:00 UTC, so it may already be done.
  Each `update` run opens (or refreshes) a PR from `updater-<branch>` into `<branch>`.
  Find it by its branch, because the title does not contain the version:
  `gh pr list -R thin-edge/meta-tedge --head updater-<branch> --state open`.
  The same PR also carries routine lock file updates,
  so check that it adds `tedge_$VERSION.bb` before treating it as the version bump.
- Merge, for each PR:
  1. Comment `/test` on the PR (needs write permission).
     This builds the images for the commit that is the PR's head at that moment.
     The checks that run without it do not build anything.
  2. Wait until the PR's head commit has the commit status `build` with state `success`
     (`gh api repos/thin-edge/meta-tedge/commits/<head sha>/status --jq '.statuses[] | select(.context == "build") | .state'`).
     No output means that the build was not started for that commit.
     If the updater has pushed a new commit since, comment `/test` again.
  3. Merge it (see "Merging the rollout's own PRs" in `SKILL.md`).
- Done when: every branch in the matrix has `meta-tedge/recipes-tedge/tedge/tedge_$VERSION.bb`
  (`gh api "repos/thin-edge/meta-tedge/contents/meta-tedge/recipes-tedge/tedge/tedge_$VERSION.bb?ref=<branch>"`),
  i.e. the `updater-<branch>` PR for every branch is merged
  (link each one; previous examples: thin-edge/meta-tedge#519, thin-edge/meta-tedge#520).

## 7. homebrew-tedge

- Repo: https://github.com/thin-edge/homebrew-tedge (default branch `main`)
- Release: `gh workflow run -R thin-edge/homebrew-tedge check_updates.yaml`.
  It commits the formula bump directly to `main`. Also runs nightly at 03:00 UTC.
- Done when: the run succeeded and `main` has a commit
  `Update version to release=$VERSION, main=...`
  (or the latest such commit already says `release=$VERSION`).

## 8. thin-edge.io-website

- Repo: https://github.com/thin-edge/thin-edge.io-website
  (work on `develop`, publish by merging `develop` into `main`)
- Steps:
  1. Branch `bump-release-$VERSION` from `develop`. Change:
     - `config.toml`: `tedge_version = "$VERSION"`
     - `data/banner.json`: the banner body, `**thin-edge.io v$VERSION**`,
       a 1 to 3 sentence summary of the highlights taken from the GitHub release notes,
       and a link to `https://github.com/thin-edge/thin-edge.io/releases/tag/$VERSION`.
       Keep the existing JSON shape; it is a single-line string with `\n` escapes.
       **Patch (bugfix) releases only change the version in the banner heading**
       (`**thin-edge.io v$VERSION**`): the text and its release-notes link
       keep the last minor release's highlights.
  2. Open a PR against `develop` titled `docs: update to thin-edge.io v$VERSION`
     (previous example: thin-edge/thin-edge.io-website#104).
     Show the banner text to the user before opening the PR.
  3. Once merged, open a PR `develop` → `main`
     titled `Merge develop to main for thin-edge.io $VERSION release`
     (previous example: thin-edge/thin-edge.io-website#105).
- Done when: both PRs are merged.

## Verification: community-testing

- Repo: https://github.com/thin-edge/community-testing
- `gh workflow run -R thin-edge/community-testing test.yaml`
  dispatches each project's test workflow (on its `main` or pinned ref) and waits for it.
  Its matrix is the source of truth for which projects are tested;
  it covers more repos than the list above (plugins etc.).
- Some downstream tests are flaky; see "Phase 3" in `SKILL.md` for how failures are triaged.
