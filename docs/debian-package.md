# Offline Debian package

The experimental repository tool creates a binary-only Debian package from a locally built
`tethercam` executable. It requires a Linux build host and `dpkg-deb` on `PATH`; it does not
download, install, configure, or start anything. Other build hosts are rejected:

```sh
cargo run --features repo-tools --bin tethercam-tools -- deb amd64 target/release/tethercam tethercam.deb
```

Use `arm64` for an arm64 binary. The architecture is supplied by the operator and is not
verified against the binary. Build the binary for the intended target first. The package version
comes from `Cargo.toml`; the only payload is `/usr/bin/tethercam` (mode `0755`). The package
contains no service definitions or maintainer scripts. Inspect it with `dpkg-deb -I tethercam.deb`
and `dpkg-deb -c tethercam.deb` before use. The output path may be overwritten by `dpkg-deb`.
