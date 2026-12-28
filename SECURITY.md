# Security

agent-dev-container is a sandbox: it decides which host folders, environment variables and
network destinations an AI agent can reach (see [docs/folder-access.md](docs/folder-access.md)
and [docs/devcontainers.md](docs/devcontainers.md#approval)). A way for a container to reach
beyond that, or to get a definition change run without approval, is a security issue.

The image build is trusted, not sandboxed: you own the definition and approve it, so its build
may read any host file it points to and use the network (see
[What the build can read](docs/devcontainers.md#what-the-build-can-read)). That isn't a security
issue by itself. A build from a definition you didn't approve is, and so is a downloaded feature
that gets a host file into the image by itself.

## Reporting a vulnerability

Please **don't open a public issue**. Report it privately through
[GitHub's private vulnerability reporting](https://github.com/craigloewen-msft/agent-dev-container/security/advisories/new)
with the steps to reproduce, the version (commit) and what an attacker gains.

Issues in the components it builds on belong to their projects:
[WSL / WSLC](https://github.com/microsoft/WSL/security/policy),
[MXC](https://github.com/microsoft/mxc) and
[Claude Code](https://github.com/anthropics/claude-code/security/policy).
