# Releasing Core Memory 2

A release publishes the `core-memory` command to PyPI as the distribution
`core-memory`: one wheel per platform, each carrying the compiled engine,
and an sdist. Nothing is published to crates.io.

The workflow is
[`.github/workflows/release-pypi.yml`](.github/workflows/release-pypi.yml).
A pushed tag starts it. It builds and checks everything, then waits for the
owner's approval before anything is uploaded.

## Once, before the first release

These are the owner's settings; a contributor cannot change them.

1. **An environment that waits for approval.** In the repository's
   Settings, under Environments, create `pypi-v2` and add the owner as a
   required reviewer. The publish job runs in that environment. Without a
   required reviewer it would upload as soon as the builds pass, without
   asking anyone.
2. **A trusted publisher on PyPI.** On pypi.org, under the `core-memory`
   project's Publishing settings, add a GitHub trusted publisher with:
   - owner `JohnnyFiv3r`
   - repository `Core-Memory`
   - workflow `release-pypi.yml`
   - environment `pypi-v2`

   The workflow then uploads with a short-lived token that PyPI issues to
   that workflow in that environment. No token is stored in the
   repository.
3. **The 1.x workflow off.** Under Actions, open "Publish to PyPI" (the
   1.x `publish-pypi.yml`) and choose "Disable workflow". It published on
   every GitHub release, using the workflow file at the release's tag, so a
   release made on a 1.x tag would otherwise try to publish 1.x again.

## Each release

1. Set the version in `[workspace.package]` and the `=` pins under
   `[workspace.dependencies]` in [`Cargo.toml`](Cargo.toml), run
   `cargo update --workspace` so `Cargo.lock` follows, and merge that
   through a pull request. This replaces the
   [development version](#between-releases) that `main` carries. The same
   pull request moves the version that the install sections of
   [`README.md`](README.md) and [`docs/guide.md`](docs/guide.md) show, and
   sets `version` in the Claude Code plugin's
   [`plugin.json`](plugins/claude-code/.claude-plugin/plugin.json) to the
   release's: Claude Code keeps an installed plugin as it is until that
   changes, so without it nobody is given a skill or a hook that changed. A
   Cargo pre-release is published to PyPI in its Python form:
   `2.1.0-alpha.1` as `2.1.0a1`, `2.1.0-rc.1` as `2.1.0rc1`; `2.1.0` is
   published as itself.
2. Tag the merged commit with `v` and the Cargo version. Either publish a
   GitHub release that creates the tag (Releases → Draft a new release,
   tag `v2.1.0`, target the branch holding the merged commit, "Set as a
   pre-release" ticked only for a pre-release), or push the tag:

   ```bash
   git tag -a v2.1.0 -m "Core Memory 2.1.0"
   git push origin v2.1.0
   ```

   The workflow refuses a tag that does not match the Cargo version. A
   GitHub release only names the tag; the tag is what starts the workflow.
3. The workflow builds:
   - Linux wheels (manylinux, x86_64 and aarch64);
   - macOS wheels (Apple silicon and Intel);
   - the sdist.

   It installs the Linux x86_64 and macOS Apple silicon wheels and runs
   `core-memory --version` on each.
4. The publish job then waits. The owner opens the run under Actions,
   checks the build jobs and the list of files it will upload, and chooses
   "Review deployments", then `pypi-v2`, then "Approve and deploy".
5. Check the release:

   ```bash
   uv tool install core-memory==2.1.0
   core-memory --version
   ```
6. Move `main` on to the next [development version](#between-releases),
   through a pull request: the released version's next patch number with
   `-dev`, so `2.1.1-dev` after `2.1.0`. It goes where step 1 put the
   release's version: the workspace version, the `=` pins and `Cargo.lock`.
   The README, the guide and the plugin keep showing the release.

A pre-release (`a`, `b`, `rc`) is installed only by someone who names it or
asks for pre-releases. `pip install core-memory` installs the newest final
release.

## Between releases

`main` carries a development version: the last release's next patch number
with `-dev`, such as `2.1.1-dev` after `2.1.0`. A build of `main` prints it
for `core-memory --version` and gives it as the version of its HTTP API's
description, so a build that holds changes no release has does not say it
is that release.

The number says that the build is later than the last release, and nothing
of what the next release will be called. After `2.1.0` that may be `2.1.1`
or `2.2.0`: step 1 sets it when the release is made. Only a release and
step 6 change the version; a pull request for anything else leaves it.

A development version is never published. The workflow refuses a tag on a
commit that carries one before it builds anything, so a release cannot be
made from `main` until step 1 has merged. A pull request that changes the
packaging still builds its wheels, with the version in the form Python
gives it (`2.1.1.dev0`), and uploads nothing.

## If something goes wrong

- **A build fails:** nothing was uploaded. Fix it through a pull request,
  delete the tag (`git push --delete origin v2.1.0`, or the tag's "…" menu
  on the Tags page), and tag the fixed commit with the same version. Leave
  step 6 until the release is out, so that the fixed commit still carries
  the release's version.
- **The workflow says the version is a development version:** the tag is on
  a commit of `main` from between releases. Delete the tag, do step 1, and
  tag the commit that step 1 merged.
- **An upload stopped part way:** PyPI keeps the files that arrived and
  never takes a file of that version again. Move the version on and
  release again.
- **A bad release was published:** yank it on PyPI. Yanking keeps it for
  anyone who pins it exactly and hides it from everyone else. Then release
  a fixed version.
- **The publish job fails with an OIDC or trusted-publisher error:** the
  PyPI publisher's owner, repository, workflow file name or environment does
  not match the four values above.
