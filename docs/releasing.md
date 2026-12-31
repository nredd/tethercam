# Releasing

Release versioning follows the [1.0 compatibility boundary](architecture.md#10-compatibility-boundary),
including its experimental ICC exceptions.

The tag-only `Release` workflow publishes to crates.io with
[trusted publishing](https://crates.io/docs/trusted-publishing), publishes a GitHub
immutable release containing the verified source `.crate` archive, `x86_64-unknown-linux-gnu` and
`aarch64-unknown-linux-gnu` binary tarballs, `amd64` and `arm64` Debian `.deb` packages,
`SHA256SUMS`, and `OCI-DIGEST.txt`, and publishes a multi-arch (`linux/amd64`, `linux/arm64`)
distroless OCI image to `ghcr.io/nredd/tethercam` with BuildKit provenance/SBOM and GitHub Sigstore
build provenance attestations. No registry token secret or personal access token belongs in GitHub.
Download all release assets into one directory and run `sha256sum -c SHA256SUMS` before
extracting or installing. The Linux binaries are dynamically linked against glibc (the release gate
verifies each binary's actual max `GLIBC_*` symbol requirement via `readelf --dyn-syms -W`, enforces
`<= 2.41` for `gcr.io/distroless/cc-debian13`, and sets each `.deb` `libc6` floor accordingly) and
`libgcc-s1 (>= 4.2)`.

The native `tethercam-tools` release-tag and disposable-CI USB/IP and V4L2 commands use the
`repo-tools` feature, which enables `test-support`. These off-by-default verification tools are
not normal camera runtime. The combined exact-commit gate must be green before release admission.

## Initial publication and authentication

The legitimate `0.0.1` crate was published from protected-main commit
`214e0abc5f52a2a129822466fcac247dabe8ccfe`. Its downloaded registry archive matched the admitted
package with SHA256 `6d6a88c21f1f9885384f975c962909650f083fee5c3dcbaf874055ad801900ac`.
The one-time bootstrap token has been revoked and the local Cargo login removed. No GitHub tag,
release or asset was created for that publication.

Crates.io requires an existing crate before configuring a trusted publisher. The configured
publisher identifies repository `nredd/tethercam`, workflow filename `release.yml` and environment
`crates-io`; **Require trusted publishing** is enabled. Future publication is OIDC-only, with no
API-token fallback. Retain a direct individual owner with verified email and a linked GitHub account;
the trusted-publisher configuration endpoint checks direct user ownership. Do not add an Actions
bot as an owner.

The existing `0.0.1` cannot be published again by this workflow. Its tag must point to the
original admitted commit, never later helper or release code. Use the exact-artifact recovery
procedure below if creating its GitHub release. Bump changed code to `0.0.2` or another unused
version before its first automated release. Never retag or reuse `0.0.1`, or skip publication
of different bytes because its version already exists.

## GitHub setup, by a repository administrator

The `crates-io` environment is configured with required reviewer `nredd`, administrator bypass
disabled, and a `v*` tag-only deployment rule. Self-review is deliberately allowed for the sole
maintainer, so this is not independent human approval. Enable Prevent self-review if a separate
approver becomes available. Verify these controls before creating tags; referencing a missing
environment can create an unprotected one.
No environment secret is required. Approve only the displayed admitted tag/commit after inspecting
the successful gate and artifact. Both the registry and GitHub release jobs use this environment.

Before any release, an administrator must separately create `oci-release` with the same reviewer,
no-bypass and tag-only controls, then set its environment variable `OCI_RELEASE_READY` to
`configured`. Verify the environment and its rules before setting that variable. A missing
variable stops the OCI job before checkout or publication; GitHub may otherwise create a missing
environment without protection. Never register `oci-release` as a crates.io trusted publisher.

`crates-io` is part of the OIDC identity. Restricting the publisher to the exact repository,
workflow filename and environment prevents other workflows from exchanging a registry token.
Only `publish` receives `id-token: write` under `crates-io`; the first-party
[`rust-lang/crates-io-auth-action`](https://github.com/rust-lang/crates-io-auth-action) exchanges
it for a short-lived token. `github-release` receives only `contents: write`, never a registry token.
`oci` uses the distinct `oci-release` identity and receives `contents: read`, `packages: write`,
`id-token: write`, and `attestations: write` to push the multi-arch container image to GHCR and
attach its provenance attestation. First-time GHCR package publication defaults to private; ensure
`ghcr.io/nredd/tethercam` package visibility is set to Public in GitHub Packages settings so
anonymous Docker and Home Assistant OS pulls succeed. All actions are pinned to full commit SHAs;
checkout does not persist repository credentials.

Release archive assembly derives `SOURCE_DATE_EPOCH` from the admitted commit, normalizes tar
metadata, and compares independently assembled tarballs and Debian packages from the same binary
inputs. This checks assembly reproducibility, not independent reproducibility of the compiled
binaries or the container base image. Release Debian assembly checks ELF architecture, derives
the GLIBC minimum from `readelf`, rejects requirements newer than 2.41, and compares the
extracted payload with the packaged templates and a private snapshot of the input executable. The
snapshot is used for inspection and assembly, and the destination is linked only after validation;
existing outputs are never replaced. The output directory must be trusted or sticky with trusted
ancestors, as for the offline Debian tool.

Under owner-approved Option A for OCI version-tag promotion, `oci` stages the multi-platform image
by digest, attaches GitHub Sigstore build provenance, and verifies the staged digest attestation
against this repository, workflow, and source commit. Before promoting `ghcr.io/nredd/tethercam:<version>`,
it runs `docker buildx imagetools inspect` and fails closed both if the tag already exists and if
inspection fails for any reason other than not-found. It then promotes that exact verified digest via
`docker buildx imagetools create -t`, verifies that the promoted tag resolves verbatim to the pushed
digest and passes `gh attestation verify`, writes `OCI-DIGEST.txt` containing
`ghcr.io/<repo>:<version>@<digest>`, and uploads it as the `oci-digest-<sha>` artifact.

GHCR does not enforce registry-level immutable tags and authorized registry writers can re-tag an
existing version tag. Option A mitigates accidental overwrite and drift through serialized
`concurrency: group: release`, pre-promotion absence checks, post-promotion exact-digest
verification, provenance attestation, and pinning the verified digest in `OCI-DIGEST.txt` inside
the immutable GitHub Release. Downstream consumers requiring strong immutability should verify and
pin by digest using `OCI-DIGEST.txt` from the GitHub Release rather than trusting a mutable tag
alone.

## Immutable releases and tag integrity

Release immutability is a **repository setting**, not a main-branch ruleset rule. Under
**Settings -> General -> Releases**, enable **Enable release immutability**. The documented REST
equivalents are:

```sh
gh api repos/nredd/tethercam/immutable-releases
gh api --method PUT repos/nredd/tethercam/immutable-releases
gh api repos/nredd/tethercam/immutable-releases
```

Read back `enabled: true`. This applies to future published releases, not historical releases.
It locks the associated tag and assets, NOT the title or release notes. Deleting a release does
not make its protected tag name reusable. GitHub generates a release attestation at publication.

`.github/rulesets/releases.json` independently denies update and deletion of `refs/tags/v*`,
including before a GitHub release exists. It permits initial tag creation, has no bypass actors,
and must not replace or alter the main ruleset or classic main protection. Before activation,
list existing rulesets and inspect every matching tag policy. Create the reviewed payload only
if no `Release tag integrity` ruleset exists:

```sh
gh api repos/nredd/tethercam/rulesets
gh api --method POST repos/nredd/tethercam/rulesets --input .github/rulesets/releases.json
# Substitute the returned ID, read back every field and compare with the payload.
gh api repos/nredd/tethercam/rulesets/ID
```

An existing policy must be inspected rather than overwritten. An API error is a stop, not a
reason to add bypasses or weaken protection. Main retains 13 active Actions-bound checks (17 once
the 4 macOS legs are restored on `#138` before `1.0.0`) and all its existing restrictions; see
[branch-ruleset.md](branch-ruleset.md).

## Each subsequent release

1. Bump `Cargo.toml`, `Cargo.lock`, and `tethercam/config.yaml` (`version`), move Unreleased changelog
   entries under the version, and merge a reviewed, gated PR. Freeze the release commit; re-run its
   combined `make all cross` gate before admission. No physical camera or locally privileged
   provisioning is needed.
2. Only after owner approval and authentication readiness, create and push `v<version>` at that
   exact protected-main commit. Tags cannot be moved or deleted; mistakes need a new version.
3. `gate` checks ancestry in protected `main`, validates tag/version with the native Rust helper,
   provisions both the synthetic USB/IP (`tethercam-tools usbip prepare`, `TETHERCAM_USBIP=1`) and
   `v4l2loopback` (`tethercam-tools v4l2 prepare`, `TETHERCAM_V4L2=1`) fixtures on the disposable
   Linux runner, installs the ARM cross C toolchains for `ring`, runs `make all cross`,
   verifies Cargo packaging (`cargo package --locked`) and publication dry-run
   (`cargo publish --dry-run --locked`), builds both `x86_64` and `aarch64` release
   binaries, smoke-tests the `x86_64` binary, builds and verifies `amd64` and `arm64` `.deb`
   packages via `tethercam-tools release-deb` (which inspects both `amd64` and `arm64` ELF headers,
   measures each binary's `GLIBC_*` symbol floor `<= 2.41`, and verifies extracted payload contents
   against the packaged templates), repeats deterministic tarball (`tar --sort=name ... | gzip -n`)
   and `.deb` assembly to confirm byte-for-byte agreement via `cmp`, widens release `.deb` asset
   permissions to `0644`, and generates and verifies `SHA256SUMS` for all archives.
   It detaches both synthetic fixtures (`tethercam-tools usbip detach` and
   `tethercam-tools v4l2 detach`, `if: always()`) even after failure and uploads the verified
   assets (`crate-<sha>`) from the gated SHA.
   Privileged CI fixture setup never runs in publication jobs or on a maintainer's host.
   Gate and publish jobs install the compiler pinned in `rust-toolchain.toml`, the same one CI uses.
4. `publish` (`needs: gate`, `environment: crates-io`) waits for environment admission, checks out
   the same SHA, installs the pinned toolchain, downloads `crate-<sha>`, repeats
   `cargo publish --dry-run --locked`, compares the rebuilt `.crate` archive byte-for-byte via
   `cmp`, authenticates via OIDC, and executes `cargo publish --locked`. It never overwrites or
   silently skips a registry version.
5. `oci` (`needs: publish`, `environment: oci-release`) checks `OCI_RELEASE_READY=configured`
   before checkout, checks out the same SHA, downloads `crate-<sha>`,
   verifies `SHA256SUMS`, stages both gated binaries into the digest-pinned distroless
   `gcr.io/distroless/cc-debian13` context (`Dockerfile`), smoke-tests both `linux/amd64` and
   `linux/arm64` containers (`--help` and `--version`), pushes the multi-arch image by digest to
   `ghcr.io/nredd/tethercam` with BuildKit provenance and SBOM, validates the pushed digest format
   (`^sha256:[0-9a-f]{64}$`), attaches and verifies a GitHub Sigstore build provenance attestation
   (`actions/attest-build-provenance`), confirms the version tag is absent (failing closed on
   anything except OCI manifest/name unknown or exact `${target}: not found`), promotes that exact
   digest to `ghcr.io/nredd/tethercam:<version>`, verifies that the promoted tag resolves verbatim
   to the pushed digest and passes attestation verification, and uploads `OCI-DIGEST.txt` as
   `oci-digest-<sha>`.
6. `github-release` (`needs: [publish, oci]`, `environment: crates-io`) checks out the same SHA,
   downloads `crate-<sha>` and `oci-digest-<sha>`, creates a **draft with all assets** (`.crate`,
   `.tar.gz`, `.deb`, `SHA256SUMS`, and `OCI-DIGEST.txt`), and publishes it with no
   post-publication upload. Global release concurrency queues runs rather than cancelling a
   partially published run.

## Failure and recovery

Do not rerun all jobs blindly. A registry publish can succeed before Cargo times out waiting for
index propagation, or a GitHub draft can exist after its creation step fails. Neither registry
versions nor immutable release tags/assets can be replaced. Retries fail closed rather than
claiming an existing version is equivalent merely because its name matches.

If Cargo definitely did not publish, fix the root cause and retry only at the unchanged admitted
commit. If `publish` succeeded and `oci` failed *before* promoting `ghcr.io/nredd/tethercam:<version>`,
verify the `oci-release` environment guard (`OCI_RELEASE_READY=configured`) and retry only `oci`
(then `github-release`) while `crate-<sha>` is retained (30 days). If `oci` promoted the version
tag and then failed during post-promotion verification or while uploading `oci-digest-<sha>`,
re-running `oci` will fail closed on the pre-promotion absence check and `oci-digest-<sha>` will
not be available: do not delete or re-tag the promoted image blindly; instead, confirm the promoted
tag resolves to the expected pushed digest and passes `gh attestation verify` against the admitted
commit SHA, and stage the verified `OCI-DIGEST.txt` manually during exact-artifact recovery below. If `oci` succeeded and
`github-release` failed before creating a draft, retry only `github-release` while `crate-<sha>`
and `oci-digest-<sha>` are both retained (30 days). Never use an artifact from a different
run/commit as a substitute.

If publication status is ambiguous, an existing draft blocks retry, or this is the manually
bootstrapped initial version, the maintainer must stop and verify:

- The protected tag resolves to the admitted full commit SHA; no tag recreation or movement.
- The crates.io version API and sparse index describe the expected non-yanked version.
- The downloaded registry `.crate` bytes/checksum match the admitted gate's `.crate` archive;
  `.cargo_vcs_info.json` identifies the admitted clean commit. Matching a version string alone
  is NOT evidence of identical content. If bytes differ, stop; publish a corrected new version.
- Any existing draft has exactly the intended assets and digests, no unexpected assets, and the
  intended tag/commit. Never replace an asset to force agreement. A published immutable release
  must already match, otherwise stop and investigate.

Only after that exact-artifact review may the maintainer use native `gh release create TAG
*.crate *.tar.gz *.deb SHA256SUMS OCI-DIGEST.txt --draft --verify-tag --target FULL_SHA --title TAG
--notes-file CHANGELOG.md` when no release exists, or finish the verified existing draft with
`gh release edit TAG --draft=false`. Stage *all* intended assets (including `OCI-DIGEST.txt`) before
that final command. For the manually bootstrapped `0.0.1` release, omit `.tar.gz`, `.deb`, and
`OCI-DIGEST.txt` because the original admitted commit predates those assets. This is explicit
recovery admission, not a workflow skip-publication switch. No initial publish, tag or release is
created by setup.

## References

- [Cargo publishing and ownership](https://doc.rust-lang.org/cargo/reference/publishing.html)
- [crates.io trusted publishing](https://crates.io/docs/trusted-publishing)
- [Current token scope UI](https://github.com/rust-lang/crates.io/blob/32d211414625a7f3584a590a32eaf26df620db58/e2e/acceptance/api-token.spec.ts-snapshots/aria.yml)
- [Publishing scope/name/email enforcement](https://github.com/rust-lang/crates.io/blob/32d211414625a7f3584a590a32eaf26df620db58/src/controllers/krate/publish.rs)
- [Trusted-publisher owner validation](https://github.com/rust-lang/crates.io/blob/32d211414625a7f3584a590a32eaf26df620db58/src/controllers/trustpub/github_configs/create.rs)
- [GitHub immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases)
- [Enable repository immutability API](https://docs.github.com/en/rest/repos/repos#enable-immutable-releases)
- [GitHub environment protection](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments)
