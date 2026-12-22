# setup-engine

A composite GitHub Action that installs the [Propel engine](../../../README.md) (`propel-engine`)
on a Linux runner with `/dev/kvm` (GitHub's x64 `ubuntu-latest` has it) and leaves its daemon
ready for later steps. It is for the engine's own CI and for integrators that talk to the HTTP
API (`/v1`); Minecraft plugin CI uses the front door's action (`uses: propelmc/propel@v1`) and
`propel dev run` instead. It:

1. installs the host tools Propel runs (`e2fsprogs iproute2 iptables jq curl acl`, apt, 5 attempts
   over ~2.5 min; `conntrack` too when the runner's mirror has it, a warning otherwise);
2. installs `/usr/local/bin/propel-engine` from a `propelmc/engine` release (verified against its
   `SHA256SUMS`, downloads retried on 429/5xx) or from `binary-path`;
3. runs `sudo propel-engine setup --ci`: runtime assets (Firecracker, guest kernel, guest root
   filesystem), the `propel` group, the KVM udev rule, and systemd's `propel.socket`, which starts
   `propel.service` on the first request. The action sends that request, so the daemon is up and
   its API token exists when the action ends;
4. grants the runner user access to `/run/propel/propel.sock` and `/var/lib/propel/api-token`
   through POSIX ACLs (`grant-access`). `propel-engine setup` adds the user to the `propel`
   group, but a group joined now only applies to new login sessions, and later steps of the job
   aren't;
5. exports the API token as `PROPEL_API_TOKEN`, masked in logs (`export-token`).

```yaml
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
      - uses: propelmc/engine/.github/actions/setup-engine@v0.3.1
        id: engine
        with:
          version: v0.3.1
      - run: propel-engine build                          # ./propel.toml → snapshot (+ propel.lock)
      - run: propel-engine spawn --json | jq .timings_ms  # load→SLP ~60–90 ms on GitHub runners
      # Or from any language: http://127.0.0.1:7171 with `Authorization: Bearer $PROPEL_API_TOKEN`.
```

Inside this repository the workflows install the binary they just built:
`uses: ./.github/actions/setup-engine` with `binary-path: ./propel-engine`.

## Inputs

| input | default | |
|---|---|---|
| `version` | `latest` | release tag of `propelmc/engine` (`v0.1.0`), or `latest`; ignored with `binary-path` |
| `binary-path` | — | an already-built `propel-engine` (from `cargo xtask dist`) to install instead |
| `install-deps` | `true` | apt-install the host tools |
| `run-setup` | `true` | `sudo propel-engine setup --ci` and start the daemon |
| `grant-access` | `true` | ACLs for the runner user on the socket and the token |
| `export-token` | `true` | `PROPEL_API_TOKEN` for later steps (masked) |

## Outputs

| output | |
|---|---|
| `binary` | `/usr/local/bin/propel-engine` |
| `version` | `propel-engine version --json` `.version` |
| `build-id` | `propel-engine version --json` `.build_id` |
| `assets-hash` | `propel-engine setup --json` `.assets_hash` (empty without `run-setup`) |

## Notes

- Root commands: `ubuntu-latest` uses sudo-rs, which ignores `sudo -E`; pass variables
  explicitly (`sudo env X=… propel-engine …`). Without `grant-access`, use `sudo propel-engine …`, or
  `sg propel -c 'propel-engine …'`.
- The ACL on the socket lasts as long as systemd's socket does: `propel.service` restarts keep
  it, `systemctl restart propel.socket` does not (re-run the action, or use `sudo`).
- Release assets this action expects: `propel-engine-<target>` (`x86_64-unknown-linux-musl`,
  `aarch64-unknown-linux-musl`) and `SHA256SUMS` with a `sha256sum` line for each. A release
  also carries `engine.json` (the manifest the front door installs from) and minisign
  signatures of both; this action checks the SHA-256 only.
- `install.sh` is the download and install step on its own (`VERSION`, `BINARY_PATH`; for tests
  and mirrors `PROPEL_RELEASE_BASE` and `PROPEL_INSTALL_DIR`).

## License

This action (`action.yml`, `install.sh`, this README) is licensed under the
[Apache License, Version 2.0](../../../LICENSE-APACHE), like the other client-side pieces of
Propel; the Propel engine it installs is AGPL-3.0-only (see the repository README).
