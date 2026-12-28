# Contributing

Issues and pull requests are welcome. For security issues, see [SECURITY.md](SECURITY.md).

## Building

You need Windows 11 with WSL ≥ 3.0.5, Rust ≥ 1.93 (MSVC) and the musl target the PTY shim
is built for:

```powershell
rustup target add x86_64-unknown-linux-musl
cargo build -p agent-dev-container
```

Before sending a pull request:

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo build --workspace
cargo test --workspace
```

[AGENTS.md](AGENTS.md) says when a change needs a test and where it goes. Most don't need one.

[docs/architecture.md](docs/architecture.md) explains how the pieces fit together, and
[docs/adding-agents.md](docs/adding-agents.md) how to add an agent.
`third_party/wslc-remote` is a git subtree of
[WSLc-remote](https://github.com/craigloewen-msft/WSLc-remote): send changes to it there.

## Releasing

Releases are published by pushing a tag from `main`. The tag must be `v` plus the exact
workspace version in [Cargo.toml](Cargo.toml); the release workflow checks this before publishing.
Use the next version (for example, `1.2.0`) that has not already been released.

1. Start from a clean checkout and sync `main`:

   ```powershell
   git switch main
   git pull --ff-only origin main
   git tag --list 'v*' --sort=-version:refname
   ```

2. Update `workspace.package.version` and the versions of `devcontainer-spec` and
   `agent-dev-container-protocol` in [Cargo.toml](Cargo.toml), then update [Cargo.lock](Cargo.lock):

   ```powershell
   cargo check --workspace
   cargo check --workspace --locked
   ```

   The first command updates the lockfile; add `--offline` if dependencies are already cached.
   Commit both files and push `main`:

   ```powershell
   git add Cargo.toml Cargo.lock
   git commit -m "Bump version to 1.2.0"
   git push origin main
   ```

3. Tag that commit and push the tag (replace `1.2.0` in these commands with your new version):

   ```powershell
   git tag -a v1.2.0 -m "v1.2.0"
   git push origin v1.2.0
   gh run list --workflow release.yml --limit 5
   gh run watch <run-id> --exit-status
   ```

The workflow runs CI, builds and packages the Windows x64 binary and MXC files, and publishes
`agent-dev-container-windows-x64.zip` with generated notes. Verify the release and its asset:

```powershell
gh release view v1.2.0
```

If it fails, inspect the run with `gh run view <run-id> --log-failed`. Do not reuse an existing tag
for a fix: publish a new patch version instead.
