# Offline Debian package

The experimental repository tool creates a binary-only Debian package from a locally built
`tethercam` executable. It requires a Linux build host and `dpkg-deb` on `PATH`; it does not
download, install, configure, or start anything. Other build hosts are rejected:

```sh
cargo run --features repo-tools --bin tethercam-tools -- deb amd64 target/release/tethercam tethercam.deb 'Example <packager@example.invalid>' 'libc6 (>= 2.34), libgcc-s1 (>= 4.0)'
```

Replace the illustrative maintainer and dependencies with the actual package maintainer and
complete dependencies for the target binary and distribution. Both are required. Dependencies
must be comma-space-separated package names with minimum versions, e.g. `libc6 (>= 2.34)`.
This deliberately restricted syntax is not the complete Debian dependency grammar. The tool
validates syntax only: it does not inspect the binary, verify architecture, dependency completeness,
versions, target compatibility, or the maintainer's identity. Determine those from the target
sysroot and package metadata; never copy the example values blindly. No host dependencies are
inferred. Use `arm64` for an arm64 binary and build it for the intended target first. The package version
comes from `Cargo.toml`; the only payload is `/usr/bin/tethercam` (mode `0755`). The package
contains no service definitions or maintainer scripts. Inspect it with `dpkg-deb -I tethercam.deb`
and `dpkg-deb -c tethercam.deb` before use. The output path must not already exist; the tool
builds in a private temporary directory beside it and publishes without replacing existing files.
