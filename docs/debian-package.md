# Offline Debian package

The experimental repository tool creates a Debian package (the `tethercam` executable plus four
systemd/sysusers/udev integration files) from a locally built `tethercam` executable. It requires a
Linux build host and `dpkg-deb` on `PATH`; it does not download, install, configure, or start
anything. For release-time verification (checking ELF architecture for `amd64`/`arm64`, deriving
the `GLIBC_*` floor `<= 2.41`, and verifying extracted payloads against the packaged templates),
the release workflow uses `tethercam-tools release-deb <arch> <binary> <output>`. The Linux
`make test` and `make coverage` gates also require `dpkg-deb` with `--root-owner-group` support
(from `dpkg` 1.19.0 or newer). Other build hosts are rejected. For offline use, cache the locked
Cargo dependencies first:

```sh
cargo run --locked --offline --features repo-tools --bin tethercam-tools -- deb amd64 target/release/tethercam tethercam.deb 'Example <packager@example.invalid>' 'libc6 (>= 2.34), libgcc-s1 (>= 4.0)'
```

Replace the illustrative maintainer and dependencies with the actual package maintainer and
complete dependencies for the target binary and distribution. Both are required. Maintainers use
`Name <address>`: ASCII letters, digits, spaces and hyphens in the name, a dot-separated local
part (letters, digits, `_+-`), and DNS-style domain labels. Dependencies
must be comma-space-separated package names with minimum versions, e.g. `libc6 (>= 2.34)`.
Versions with Debian epochs (`:`) are not accepted. This deliberately restricted syntax is not
the complete Debian dependency grammar. The tool
validates syntax only: it does not inspect the binary, verify architecture, dependency completeness,
versions, target compatibility, or the maintainer's identity. Determine those from the target
sysroot and package metadata; never copy the example values blindly. No host dependencies are
inferred. Use `arm64` for an arm64 binary and build it for the intended target first. The package version
comes from `Cargo.toml`; the input must resolve to a regular file. Linux procfs must be mounted at `/proc` so the pinned input can be reopened safely. The package
payload installs `/usr/bin/tethercam` (mode `0755`) and four `0644` integration files:
`/usr/lib/systemd/system/tethercam.service` (using `StateDirectory=tethercam`, mode `0700`),
`/usr/lib/systemd/system/tethercam@.service` (`--config /etc/tethercam/%i.toml`),
`/usr/lib/sysusers.d/tethercam.conf`, and `/usr/lib/udev/rules.d/70-tethercam.rules` (granting
`GROUP="tethercam"` and `TAG+="uaccess"` on Sony `054c` USB nodes, Still Image `060101` USB
cameras from Canon `04a9`, Nikon `04b0`, and Fujifilm `04cb`, and `uvcvideo` `/dev/video*` nodes,
plus disabling USB autosuspend on Logitech Brio `046d:085e`/`046d:086b` devices). On
matched `uvcvideo` nodes, `GROUP="tethercam"` overrides the distro default `GROUP="video"`; add
any foreground user that needs V4L2 access to `tethercam` (or override the rule locally). The
package contains no maintainer scripts; after installing, apply `systemd-sysusers`, reload udev
(`sudo systemd-sysusers && sudo udevadm control --reload-rules && sudo udevadm trigger`), and
prepare the private config directory and file before enabling the service. Both units run as
`tethercam`: its account must be able to traverse the config directory and read the `0600` config
file. Do not make credentials group- or world-readable.

For the default single-instance unit (`tethercam.service`):

```sh
sudo install -d -m 0700 -o tethercam -g tethercam /var/lib/tethercam
sudo -u tethercam /usr/bin/tethercam setup --config /var/lib/tethercam/config.toml
sudo -u tethercam test -r /var/lib/tethercam/config.toml
```

For a templated instance (`tethercam@<name>.service`), replace `example` with the desired instance
name:

```sh
sudo install -d -m 0700 -o tethercam -g tethercam /etc/tethercam
sudo -u tethercam /usr/bin/tethercam setup --config /etc/tethercam/example.toml
sudo -u tethercam test -r /etc/tethercam/example.toml
```

Do not overwrite an existing configuration or change ownership of an existing directory without
first checking its contents and owner. Store the setup output securely. Prebuilt `amd64` and `arm64` `.deb` packages
are also published on GitHub Releases alongside `SHA256SUMS`. Inspect any package with `dpkg-deb -I tethercam.deb`
and `dpkg-deb -c tethercam.deb` before use. The output path must not already exist; the tool
builds in a private temporary directory beside it and publishes without replacing existing files.
The `.deb` is published with mode `0600` regardless of umask. To share it, explicitly widen its
permissions after the build (`release.yml` widens release `.deb` assets to `0644`; see
[`releasing.md`](releasing.md)).
Both the temporary parent (`TMPDIR`, normally `/tmp`) and output parent must be trusted directories,
or sticky directories owned by a trusted user, with trusted ancestors. Mode `0700` protects the
wrapper contents but cannot stop another user renaming the wrapper in an unprotected parent.
