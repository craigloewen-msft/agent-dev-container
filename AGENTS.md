# Working in this repo

[docs/architecture.md](docs/architecture.md) explains how the pieces fit together.

## What is trusted

The sandbox is for the **run**: what the agent's container can see and reach. The **image build
is not sandboxed**, on purpose. The user owns the definition and approves it before it's used,
so its build may read any host file it points to (a build context or local feature outside the
workspace, links in them) and use the network. That is not an isolation bug: don't add limits or
tests for it.

What still holds:

- Nothing is built from a definition that isn't approved, and the agent can't approve one.
- What others wrote, such as a downloaded feature's archive, doesn't get to choose host files:
  the user approved using it, but the review doesn't show what's in it.

## Commands

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo clippy -p agent-dev-container-pty-shim -p agent-dev-container-protocol --all-targets --locked --target x86_64-unknown-linux-musl
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --locked -- --ignored   # checks against live services, before a release
```

The PTY shim's suite only runs on Linux (in WSL: `cargo test -p agent-dev-container-pty-shim`).

## Testing: test promises, not prompts

Tests protect the promises below. They are not a record of what was changed or asked for.

| Promise | Suite |
| --- | --- |
| **Definitions**: a `devcontainer.json` means what the spec says | `crates/devcontainer-spec/tests/spec.rs` |
| **Isolation**: the container sees and reaches only what is shared, and `.git` is read-only | `crates/agent-dev-container/src/tests/isolation.rs` |
| **Approval**: nothing from an unapproved definition is used | `crates/agent-dev-container/src/tests/approval.rs` |
| **Host files**: we never delete what isn't ours | `crates/agent-dev-container/src/tests/cleanup.rs`, `crates/agent-dev-container/tests/cli.rs` |
| **Terminal**: a run ends with its command, with all its output and its exit code | `crates/agent-dev-container-pty-shim/tests/terminal.rs` |

### When you change something

1. The default is **no new test**. Most changes need none; say so in one line when you finish.
2. To reproduce a bug, use a throwaway script or test, and don't commit it.
3. If a promise changed or was broken, add or edit a row in its suite's table.
4. Add a test function only when no table fits, and a suite file only for a new promise. Say why
   when you finish.
5. When behavior is removed, remove its rows. When rows overlap, merge them.

### Keep a test only if all of these are true

- It fails for a break that a user would notice.
- It still passes if the code behind it is rewritten.
- No other row covers it.
- Its name states the rule, not the bug, the prompt or the function.

### Don't

- Put tests in product files. They go in the crate's `tests/` folder, or in `src/tests/` for the
  app crate, which is an executable and has no public API. CI enforces this.
- Mock our own code. Use real files in a scratch folder, and the real executable.
- Assert on message wording, constants, call order or timing.
- Add product code or dependencies, or make functions visible, just for a test.

### Design for it

Put decisions in functions that take data and return data, and keep files, the network and
processes at the edges. If something is hard to test, fix the design instead of adding a mock.
