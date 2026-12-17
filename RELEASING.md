# Releasing Stratum

Pushing a version tag runs `.github/workflows/release.yml`, which publishes
`ghcr.io/yedasavg/stratum`, `ghcr.io/yedasavg/stratum-dashboard` and
`ghcr.io/yedasavg/stratum-lite` for linux/amd64 and linux/arm64.

## Checklist

1. Move the `[Unreleased]` entries in `CHANGELOG.md` under the new version
   and date, and update the compare links at the bottom.
2. Merge to `main` and wait until CI is green on that commit.
3. Tag that commit on `main` and push the tag:

   ```bash
   git checkout main && git pull
   git tag v0.2.0
   git push origin v0.2.0
   ```

4. Watch the "Release images" run in the Actions tab. Its first job stops the
   release if the tag is not a version (`vX.Y.Z` or `vX.Y.Z-rc.N`), if the
   tagged commit is not on `main`, or if CI (`ci.yml`) and the Docker image
   checks (`docker.yml`, which smoke tests the Lite image) did not pass for
   that commit on `main` (a green pull request run does not count). It waits
   up to 30 minutes for each run that is still going. `docker.yml` runs on a
   push only when image files changed; for a commit that changed none (docs
   only, for example), start "Docker images" by hand on `main` from the
   Actions tab before tagging, or re-run "Release images" after it passed.
   A run started by hand checks the newest commit on `main`, so always tag
   the newest commit on `main`; tagging an older one can leave it with no
   `docker.yml` run, and the release then stops after about 2 minutes.
5. Create the GitHub release from the tag, using the CHANGELOG section.

## First release of a package only: make it public

New GHCR packages on a personal account start **private**, so anonymous
`docker compose pull` fails with `denied` and `setup.sh` falls back to
building from source. After the first release run that publishes a package,
for **each** new package (`stratum`, `stratum-dashboard`, and from the first
release with Stratum Lite also `stratum-lite`):

1. Open the package from the profile's Packages tab, then Package settings.
2. Change visibility to **Public**.
3. Check that the package shows the Stratum repository as linked. The images
   carry the `org.opencontainers.image.source` label, so this normally
   happens on its own; if not, use "Connect repository".
4. Test from a machine that is not logged in to ghcr.io:
   `docker pull ghcr.io/yedasavg/stratum:0.2.0` (and the same for
   `stratum-dashboard` and `stratum-lite`).

## Which tags move

- `vX.Y.Z` publishes `X.Y.Z` and `X.Y`. It also moves `latest`, but only if
  it is the highest final version tagged so far. A patch for an older line
  (say `v0.2.5` after `v0.3.0`) leaves `latest` alone. It does still move
  `0.2`, which is what you want for that line.
- `vX.Y.Z-rc.N` (any tag with a `-`) publishes only `X.Y.Z-rc.N`.
- Other tags (`v0.2`, `v1`, `vtest`) do not start the workflow, or are
  rejected by its first job.

## Build cache and timing

Pushes to `main` that touch the images save a build cache for both platforms
(`docker.yml`). Release runs read it but never write to it, because a cache
saved under a tag cannot be used by any other run. If `main` has no cache yet,
the release compiles every Rust dependency from scratch; arm64 then takes the
longest, and the job timeout (90 minutes) leaves room for that.

The backend and Lite caches keep the compiled Rust dependencies (`mode=max`).
The dashboard caches keep only the final image layers (`mode=min`), so all
caches together stay under GitHub's 10 GB per repository. If they outgrow it,
GitHub evicts the oldest caches first and the next build compiles more. Runs on `main` queue
instead of cancelling each other, so a cache that is being saved is not cut
off.

## If something fails

- Build job failed: fix the cause on `main`, delete the tag
  (`git push --delete origin vX.Y.Z && git tag -d vX.Y.Z`) and tag again.
- Only the publish (merge) job failed: re-run just that job. The per-platform
  digests are kept for 7 days.
- Dry run: start "Release images" by hand from the Actions tab. It builds all
  three images for both platforms and pushes nothing. Run on `main`, it also saves
  the build cache.

## Stratum Lite image

`stratum-lite` is built from `Dockerfile.lite` (static dashboard plus the
`stratum` binary). The release passes the tagged commit as `STRATUM_GIT_REV`,
so `docker run --rm ghcr.io/yedasavg/stratum-lite:X.Y.Z version` prints it.
Pull requests already build it and smoke test it on amd64 (`docker.yml`):
the container must answer `/health`, report the health status `healthy`
within 45 s, run its main process as uid 10001, store a log and return it,
and its unpacked size must stay under 200 MB (the target is under 160 MB).

`setup.sh` settings for scripted installs (exported before running it, not
read from `.env`): `STRATUM_SETUP=lite|full` picks the mode (without a
terminal, setup keeps an existing install's mode, else picks Lite and says
so), `LLM_PROVIDER`, `OLLAMA_MODE=bundled`, `GROQ_API_KEY`, `OLLAMA_MODEL`
and `STRATUM_BUILD_FROM_SOURCE=1`.
