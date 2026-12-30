# Main branch ruleset

`.github/rulesets/main.json` is the GitHub repository ruleset request body. It is proposed
configuration, not evidence of live enforcement. Repository administrators activate it only
after the new jobs have completed successfully and the current merge train is stable.

## Inventory

| Workflow | Required contexts | Gate |
| --- | --- | --- |
| `fmt.yml` | `fmt` | `make fmt-check` |
| `lint.yml` | `clippy (ubuntu-latest)` | `make lint` |
| `check.yml` | `native-check (ubuntu-latest)` | `make check`, all targets and features |
| `test.yml` | `test (ubuntu-latest)`, `test (ubuntu-24.04-arm)` | `make test`, nextest and doctests |
| `test.yml` | `msrv` | Library and binary check on Rust 1.94 |
| `test.yml` | `policy` | `cargo test --test repository_policy` |
| `docs.yml` | `rustdoc` | `make doc`, warnings denied |
| `bench.yml` | `bench` | PR: `make bench-check`, compile and smoke-run every benchmark |
| `cross.yml` | `check (aarch64-unknown-linux-gnu)`, `check (armv7-unknown-linux-gnueabihf)` | Embedded cross checks, all features |
| `deny.yml` | `deny` | `make deny` (`cargo deny check`) on the pinned toolchain |
| `coverage.yml` | `coverage` | `make coverage`, exact 100% per-file lines/functions/regions across `src/` (including test modules; implicit filename exclusions disabled); `src/media/vaapi/native.rs` is loudly omitted across all scopes (`HW ENCODER LEAF:`), and hosted Linux `coverage` enforces 100% on every other compiled `src/` file (driving `nusb_backend.rs` via VHCI/USB/IP and `v4l2/native.rs` via `v4l2loopback`) |

## macOS 27 legs

Temporarily disabled during GitHub's hosted macOS runner outage (`Refs #138.`): all 4 `xcode-27`
legs (`clippy (macos)`, `native-check (macos)`, `test (macos)`, `coverage-macos`) and their 4
ruleset contexts are removed so PRs can merge on the 13 active Linux/cross/policy checks.
`.github/actions/assert-xcode-27` remains intact so re-enabling is a single revert. All 4 legs and
the full 17-check ruleset must be restored on `#138` before `1.0.0`. Disabling requires confirming
the 13 active checks pass on the PR head, then `PUT`ting the 13-check payload to the live
`Main branch gates` ruleset and updating classic branch protection to drop `clippy (macos)` and
`test (macos)` before merge; re-enabling requires reverting, confirming all 17 checks (including
the 4 `xcode-27` jobs) pass on the revert PR head, then restoring the 17-check ruleset payload and
classic branch protection before merging.

When enabled, every macOS leg runs on the `xcode-27` hosted label: Apple Silicon (arm64) only, macOS 27, Xcode 27 (image
[readme](https://github.com/actions/runner-images/blob/main/images/macos/xcode-27-arm64-Readme.md)).
GitHub does not publish a `macos-27` label: Xcode-based images are named for the Xcode major, not
the OS. Contexts never embed the label or version: matrix legs use the value `macos` and map it to
the label in `runs-on`. The next image bump edits the
workflows and `.github/actions/assert-xcode-27`, never the ruleset.

The composite action `.github/actions/assert-xcode-27` runs right after checkout in each leg, prints
`sw_vers` and `xcodebuild -version`, and fails unless the arch is `arm64` and the OS and Xcode majors
are both 27, so a retargeted label cannot silently gate on another image. `tests/repository_policy.rs`
requires it in every leg and rejects any other `macos*` matrix value or label.

The image is a scarce hosted pool, so only gates that add information on macOS get a leg.

| Gate | macOS 27 leg | Why |
| --- | --- | --- |
| `clippy`, `native-check`, `test` | `macos` replaces `macos-latest` in the existing matrices | Same gates, newer image; no duplicate macOS 26 leg |
| `coverage` | standalone `coverage-macos` job | Keeps Linux `coverage` unchanged (100% across every compiled `src/` file except `vaapi/native.rs`, driving `nusb_backend.rs` via VHCI and `v4l2/native.rs` via `v4l2loopback`) while strictly enforcing 100% across all macOS-compiled `src/` files (including `icc/native_map.rs`) with only `vaapi/native.rs` and the two bare hardware leaf adapters (`nusb_backend.rs` and `icc/native.rs`) loudly omitted ([#126](https://github.com/nredd/tethercam/issues/126)) |
| `rustdoc` | none | `clippy` and `native-check` already compile the macOS `cfg` code with all features; only a macOS-only intra-doc link could differ |
| `bench` | none | `clippy --all-targets` compiles every benchmark on macOS; the smoke run is platform independent |
| `msrv` | none | Known gap: macOS-only `cfg` code is not checked on Rust 1.94; add a leg when macOS-only code grows |
| `fmt`, `policy` | none | `rustfmt` and the policy test read repository files and are platform independent; a second run is pure duplication |
| `deny` | none | `deny.toml` sets no `targets`, so the Linux job already audits the all-platform dependency graph; the pinned action is a Docker action that does not run on macOS |
| `cross` | none | Cross-compiles to Linux targets only; a macOS host adds nothing |

When enabled, macOS coverage (`coverage-macos`) runs as a standalone `xcode-27` job alongside Linux `coverage`
so the existing Linux context name stays unchanged. Across all targets and CI scopes, the
owner-approved hardware-only VA-API GPU leaf `src/media/vaapi/native.rs` is loudly omitted
(`HW ENCODER LEAF:`), while `src/media/vaapi.rs` and `src/media/select.rs` stay at 100%. Under
the owner-approved policy for
[#126](https://github.com/nredd/tethercam/issues/126), pure ICC mappings, conversions, event
draining and their unit tests live in `src/transport/icc/native_map.rs` (strictly enforced at
100% on macOS alongside every other macOS-compiled `src/` file), while `coverage-macos` loudly
omits only `src/media/vaapi/native.rs` and the two bare hardware leaf adapters:
`src/transport/usb/nusb_backend.rs` (already
100% covered on Linux CI via VHCI/USB/IP) and thin delegation-only `src/transport/icc/native.rs`
(verified by hardware-owner `icc_sample` runs). Hosted Linux `coverage` enforces 100% across
every other compiled `src/` file (covering `nusb_backend.rs` via VHCI/USB/IP and
`v4l2/native.rs` via `v4l2loopback`); local non-CI Linux additionally omits `nusb_backend.rs`
when VHCI is absent and `v4l2/native.rs` when `TETHERCAM_V4L2 != 1`.

## Transition from `macos-latest`

The live ruleset requires `clippy (macos-latest)`, `native-check (macos-latest)` and
`test (macos-latest)`. Matrix contexts are named after their axis value, so replacing the value
renames the context and a PR that renames them cannot go green under the live ruleset. The parent
edits the live ruleset in place before merging, once the new contexts have completed green on the
PR head (the `PUT` below, with the payload from this PR):

- Add `clippy (macos)`, `native-check (macos)`, `test (macos)`
- Remove `clippy (macos-latest)`, `native-check (macos-latest)`, `test (macos-latest)`
- Every other context keeps its name

Open PRs must be rebased onto the merged workflows to report the new contexts.

All 13 active checks (17 when the 4 macOS legs are restored on `#138` before `1.0.0`) are
individual GitHub Actions jobs, not an optional aggregate. Actions app ID
`15368` was read from this repository's real check runs; every context is bound to it. No
nullable integration IDs. Benchmark timings on shared runners are not a threshold: full
benchmarks run on `main` and retain artifacts. `release.yml` is tag-only; its `gate` and
`publish` jobs cannot be required PR checks. Publishing still requires its own release gate
and environment. No release/dispatch-only status is included.

`tests/repository_policy.rs` parses every owned workflow and expands the current static
single-axis job matrices. It rejects context drift, missing/extra/duplicate contexts, unbound
apps, filtered PR triggers, conditional/dependent/optional jobs and unsupported matrix shapes.
It also checks the gate commands and required platforms. Tests run in `make test` (therefore
`make all`) and the dedicated `policy` job. The dev-only `serde_json` and `serde-saphyr`
dependencies parse JSON/YAML in Rust; they add no runtime dependency or native code.
`Cargo.toml` excludes this repository-only test from the published crate because its workflow,
ruleset and Makefile inputs are repository administration assets, not package functionality.
The test remains active in source checkouts and CI. Packaging validation must inspect the
actual `.crate` archive and run its extracted test suite, not just `cargo package`'s library build.

## Semantics and existing protection

- Target `~DEFAULT_BRANCH`, currently `main`, not a wildcard over contributor branches. A
  default-branch rename intentionally follows the new default; update workflow push branches
  at the same time. PR triggers are unfiltered, including PRs from forks. A fork's independent
  repository does not inherit this ruleset, but its PR into this repository does. First-time
  fork workflow approval can delay checks; do not bypass it or substitute skipped checks.
- `enforcement: active`, no bypass actors, including administrators. Block deletion and
  non-fast-forward updates; require linear history and resolved review conversations.
- Require PRs with **zero** required approvals, no code-owner or last-push approval requirement.
  This enables conversation resolution without adding a human-review blocker. It also blocks
  direct pushes, including administrator fast-forwards; land through the protected PR path.
- `strict_required_status_checks_policy: false` preserves classic protection's non-strict
  behavior. Independent green heads do not rerun solely because `main` advanced. This is not
  a combined-tree guarantee; gate an integration/rebase explicitly when a dependency needs it.
- `do_not_enforce_on_create: false` applies status checks to creation too.
- The initial read-only baseline was 13 classic contexts, admin enforcement enabled, linear
  history and conversation resolution required, force pushes and deletion disabled, no human
  approval requirement, and no repository rulesets. The payload keeps these restrictions and
  adds native checks and the policy check. Keep classic protection unchanged during activation
  and verification; both policies apply. This PR does not modify either live mechanism.

## Activate with gh

Run from a clean checkout of the merged policy commit. Use an authenticated repository
administrator (`gh auth status`); never print tokens. Review the exact payload first. Do not
activate while the new checks are nonexistent, pending, skipped, neutral or failing.

Before merging this PR, the parent records its exact head and requires all owned jobs to
finish successfully, not merely the old required subset:

```sh
set -eu
repo=nredd/tethercam
pr=123 # substitute the policy PR number
head=$(gh pr view "$pr" -R "$repo" --json headRefOid --jq .headRefOid)
gh pr checks "$pr" -R "$repo" --json name,state,link
# Save the actual check runs; include pagination, never infer success from a missing check.
gh api --paginate --slurp "repos/$repo/commits/$head/check-runs?per_page=100" > check-runs.json
jq -e --slurpfile policy .github/rulesets/main.json '
  [.[].check_runs[]] | sort_by(.id) | group_by([.name,.app.id]) | map(last) as $runs |
  $policy[0].rules[] | select(.type == "required_status_checks") |
  all(.parameters.required_status_checks[];
    . as $required | any($runs[];
      .name == $required.context and .app.id == $required.integration_id and
      .status == "completed" and .conclusion == "success"))
' check-runs.json
# Reconfirm headRefOid still equals $head; record final reviews and CI run IDs.
```

The check-run comparison selects the latest attempt for each name/app pair; an older success
cannot mask a newer failed attempt. The parent also inspects the current PR run set. After the PR lands, require the
same inventory green on the shipped policy commit and confirm the train is stable. Then:

```sh
set -eu
repo=nredd/tethercam
payload=.github/rulesets/main.json
cargo test --test repository_policy || exit 1
# Read-only baseline; keep this classic protection in place.
gh api "repos/$repo/branches/main/protection"
gh api --paginate "repos/$repo/rulesets?per_page=100"
# Idempotency by unique repository ruleset name. Stop on duplicates, never pick an arbitrary ID.
ids=$(gh api --paginate "repos/$repo/rulesets?per_page=100" \
  --jq '.[] | select(.name == "Main branch gates" and .source_type == "Repository") | .id') || exit 1
case "$ids" in
  '') gh api --method POST "repos/$repo/rulesets" --input "$payload" --jq .id ;;
  *'
'*) printf '%s\n' 'Duplicate ruleset names; inspect before updating' >&2; exit 1 ;;
  *) gh api --method PUT "repos/$repo/rulesets/$ids" --input "$payload" --jq .id ;;
esac
```

The POST/PUT prints the ruleset ID, not a token. Rerunning updates the one named ruleset;
never create another overlapping copy. An API error is a stop, not permission to weaken the
payload. Do not delete or disable classic protection as part of these commands.

## Read back and verify

Use the returned ID. This compares every owned field, allowing only server-supplied optional
PR parameters; rules and contexts are order-independent. Extra rule types still fail.

```sh
set -eu
id=123 # substitute the returned repository ruleset ID
repo=nredd/tethercam
gh api "repos/$repo/rulesets/$id" > live-ruleset.json
# Normalize expected and live JSON with the same projection.
for input in .github/rulesets/main.json live-ruleset.json; do
  jq -S '{name,target,enforcement,bypass_actors,conditions,rules: [
    .rules[] | if .type == "pull_request" then
      {type,parameters:(.parameters | {dismiss_stale_reviews_on_push,
        require_code_owner_review,require_last_push_approval,
        required_approving_review_count,required_review_thread_resolution})}
    elif .type == "required_status_checks" then
      {type,parameters:(.parameters | {strict_required_status_checks_policy,
        do_not_enforce_on_create,required_status_checks:(.required_status_checks | sort_by(.context))})}
    else . end] | sort_by(.type)}' "$input" > "$input.normalized"
done
diff -u .github/rulesets/main.json.normalized live-ruleset.json.normalized
# Inspect effective rules on the actual branch, including inherited policies.
gh api "repos/$repo/rules/branches/main"
gh api "repos/$repo/branches/main/protection"
```

Require an empty diff: all 13 active contexts (17 when the 4 macOS legs are restored on `#138`
before `1.0.0`) and Actions IDs, active enforcement, default-branch
inclusion with no exclusions, no bypass actors, no force pushes/deletion, linear history,
conversation resolution, zero mandatory approvals, and non-strict checks. Confirm classic
protection still matches the baseline. Keep read-back JSON outside Git or remove the temporary
files; only the reviewed payload is checked in. Parent owns activation and this receipt.
