# M13 · Desktop app: learn before building

**Purpose:** prepare for [M13 · Desktop app](https://github.com/Youdahe123/youdaheDB/milestone/13): package the database as a local-first app, manage projects/data, provide query and graph workflows, and connect local AI tooling without requiring an account for v0.1.

## Study path

1. **Understand the app boundary.** Read the project's [desktop architecture notes](../../app/README.md), then Tauri's guide to [embedding sidecar binaries](https://tauri.app/develop/sidecar/). Trace packaging, process spawn, health/readiness, stdout/stderr, crashes, SIGTERM, app quit, upgrades, and data-directory ownership.
2. **Treat the webview as an untrusted UI boundary.** Study Tauri's [security model](https://tauri.app/security/) and capability configuration. Minimize commands exposed to the frontend, validate all arguments in the Rust host, and bind the bundled database to localhost unless the user explicitly configures remote access.
3. **Credentials belong in the OS credential store.** Read Apple's [Keychain Services documentation](https://developer.apple.com/documentation/security/keychain_services) and the project issue about saved remote passwords. Avoid plaintext config, logs, command-line arguments, and frontend storage; define migration and deletion behavior.
4. **Local agent integration.** Read the official [Model Context Protocol introduction](https://modelcontextprotocol.io/docs/getting-started/intro) and the project's [MCP security guidance](../mcp.md). Start with read-only, least-privilege access and explicit user approval for destructive operations.
5. **Test an actual first-use journey.** Review [M13's roadmap](https://github.com/Youdahe123/youdaheDB/issues/140) and [the v0.1 launch criteria](https://github.com/Youdahe123/youdaheDB/issues/160). Test install, first launch, create project, browse/query, restart, update, and uninstall/retained-data choices on each supported OS.

## Before implementation, be able to explain

- Who owns the database process, and how is a stale process detected and shut down?
- What stops a malicious or compromised webview from invoking arbitrary filesystem or shell operations?
- Where are project data and credentials stored, and what happens on app reset or uninstall?
- Which commands are allowed to the local MCP client, and how are writes separately authorized?
- Can the UI surface database errors without hiding them or exposing secrets?

## Traps to keep visible

“Local” does not make a webview privileged API safe. Sidecar failures and partial upgrades need explicit handling. App auto-start must not create an unintended network listener. UI state is not a source of truth for security decisions; enforce permissions in the server/host process.

**Project reading:** [M13 scope and deferred features](https://github.com/Youdahe123/youdaheDB/issues/140), [app architecture](../../app/README.md), [MCP guidance](../mcp.md).
