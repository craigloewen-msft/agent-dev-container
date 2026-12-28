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
