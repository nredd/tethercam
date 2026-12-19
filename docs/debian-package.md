# Offline Debian package

The experimental repository tool creates a binary-only Debian package from a locally built
`tethercam` executable. It requires a Linux build host and `dpkg-deb` on `PATH`; it does not
download, install, configure, or start anything. The Linux `make test` and `make coverage`
gates also require `dpkg-deb` with `--root-owner-group` support (from `dpkg` 1.19.0 or newer).
Other build hosts are rejected. For offline use, cache the locked Cargo dependencies first:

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
`/usr/lib/systemd/system/tethercam.service`, `/usr/lib/systemd/system/tethercam@.service`
(`--config /etc/tethercam/%i.toml`), `/usr/lib/sysusers.d/tethercam.conf`, and
`/usr/lib/udev/rules.d/70-tethercam.rules` (granting `GROUP="tethercam"` and `TAG+="uaccess"` on
Sony `054c` USB nodes and `uvcvideo` `/dev/video*` nodes, plus disabling USB autosuspend on Logitech
Brio `046d:085e`/`046d:086b` devices). The package contains no maintainer scripts; after
installing, apply `systemd-sysusers`, reload udev (`sudo systemd-sysusers && sudo udevadm control --reload-rules && sudo udevadm trigger`),
and prepare `/var/lib/tethercam/config.toml` (or `/etc/tethercam/<name>.toml` for `tethercam@<name>.service`)
with `tethercam setup` before enabling the service. Both units run as `tethercam`: its account
must be able to traverse the config directory and read the `0600` config file. Do not make
credentials group- or world-readable. For a new instance, provision a private directory and run
setup as the service account, replacing `example` with the desired instance name:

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
permissions after the build.
Both the temporary parent (`TMPDIR`, normally `/tmp`) and output parent must be trusted directories,
or sticky directories owned by a trusted user, with trusted ancestors. Mode `0700` protects the
wrapper contents but cannot stop another user renaming the wrapper in an unprotected parent.
