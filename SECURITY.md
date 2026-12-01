# Security Policy

## Local-First Execution Model

Seamlock runs locally against your git repository and communicates with local AI agent CLIs (OpenCode, Claude Code) over loopback TCP (`127.0.0.1`).

- **Remote / container daemon authentication:** When exposing Seamlock's live daemon across container or network boundaries, configure `serve_with_auth` and set `SEAMLOCK_AUTH_TOKEN` so unauthenticated requests are rejected.
- **No telemetry:** Seamlock does not send source code, symbol graphs, or run logs to any external service.

## Reporting a Vulnerability

If you discover a security vulnerability (e.g., command injection in git/shell wrappers, path traversal in MCP tool arguments, or daemon auth bypass), please open a private security advisory on GitHub at:

https://github.com/lucas-rus/seamlock/security/advisories/new
