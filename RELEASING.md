# Releasing Stratum

Pushing a version tag runs `.github/workflows/release.yml`, which publishes
`ghcr.io/yedasavg/stratum` and `ghcr.io/yedasavg/stratum-dashboard` for
linux/amd64 and linux/arm64.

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
   tagged commit is not on `main`, or if CI did not pass for that commit on a
   push to `main` (a green pull request run does not count). It waits up to
   30 minutes for a CI run that is still going.
5. Create the GitHub release from the tag, using the CHANGELOG section.

## First release only: make the packages public

New GHCR packages on a personal account start **private**, so anonymous
`docker compose pull` fails with `denied` and `setup.sh` falls back to
building from source. After the first release run finishes, for **both**
packages (`stratum` and `stratum-dashboard`):

1. Open the package from the profile's Packages tab, then Package settings.
2. Change visibility to **Public**.
3. Check that the package shows the Stratum repository as linked. The images
   carry the `org.opencontainers.image.source` label, so this normally
   happens on its own; if not, use "Connect repository".
4. Test from a machine that is not logged in to ghcr.io:
   `docker pull ghcr.io/yedasavg/stratum:0.2.0`.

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

The backend caches keep the compiled Rust dependencies (`mode=max`). The
dashboard caches keep only the final image layers (`mode=min`), so all caches
together stay under GitHub's 10 GB per repository. Runs on `main` queue
instead of cancelling each other, so a cache that is being saved is not cut
off.

## If something fails

- Build job failed: fix the cause on `main`, delete the tag
  (`git push --delete origin vX.Y.Z && git tag -d vX.Y.Z`) and tag again.
- Only the publish (merge) job failed: re-run just that job. The per-platform
  digests are kept for 7 days.
- Dry run: start "Release images" by hand from the Actions tab. It builds both
  images for both platforms and pushes nothing. Run on `main`, it also saves
  the build cache.
