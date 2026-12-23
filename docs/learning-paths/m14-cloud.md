# M14 · youdaheDB Cloud: learn before building

**Purpose:** prepare for the Cloud roadmap in [issue #159](https://github.com/Youdahe123/youdaheDB/issues/159). This is currently a roadmap issue, not one of the repository's created GitHub milestones. Cloud is explicitly deferred until after local-first v0.1; it must not be treated as a launch prerequisite.

## Study path

1. **Transport security first.** Read [RFC 8446 (TLS 1.3)](https://www.rfc-editor.org/rfc/rfc8446.html). Understand certificate validation, hostname verification, key rotation, termination points, and why authentication without an encrypted transport does not protect credentials or data in transit.
2. **Account sign-in is not project authorization.** Read the [OAuth 2.0 Security Best Current Practice, RFC 9700](https://www.rfc-editor.org/rfc/rfc9700.html) and OpenID Connect's [Core specification](https://openid.net/specs/openid-connect-core-1_0.html). Separate identity (who signed in) from authorization (which project and operation they may access); scope API keys by project, purpose, and privilege, and define revocation/rotation.
3. **Multi-tenant isolation and abuse controls.** Study OWASP's [Multi-Tenant Security Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Multi_Tenant_Security_Cheat_Sheet.html). Every lookup, credential, background job, cache key, backup, log, and admin action needs an explicit tenant boundary. Add quotas/rate limits and test cross-tenant access attempts.
4. **Operations are a launch gate.** Design backup/restore, monitoring, incident response, abuse handling, and account/project deletion before accepting customer data. Map each data copy (primary, WAL, backup, logs, cache) to retention and deletion behavior. Make restore and deletion testable procedures, not UI claims.
5. **Deployment remains provider-agnostic until decided.** The roadmap defers hosting and free-tier choices to [issue #161](https://github.com/Youdahe123/youdaheDB/issues/161). Keep provider-specific assumptions out of the auth, project, and database contracts until that decision is made.

## Before implementation, be able to explain

- Which endpoint terminates TLS, and how are certificates, renewal, and internal hops protected?
- How is a user mapped to a project on every request, including async tasks and admin/support tools?
- How are API keys generated, stored, displayed once, scoped, rotated, revoked, and audited?
- What is the backup RPO/RTO, and how is deletion propagated to backups and observability data?
- What resource limits prevent one project from exhausting shared CPU, disk, memory, connections, or request capacity?

## Traps to keep visible

Do not expose hosted projects before TLS, account/project authorization, scoped credentials, and the operational safeguards listed in #159 are ready. A globally valid API key without project scoping is a tenant-isolation hazard. OAuth does not replace authorization checks. Never put secrets or customer payloads in logs, analytics, or prompts.

**Project reading:** [M14 Cloud roadmap and launch gate](https://github.com/Youdahe123/youdaheDB/issues/159), [hosted projects](https://github.com/Youdahe123/youdaheDB/issues/154), [credentials](https://github.com/Youdahe123/youdaheDB/issues/155), and [Cloud operations](https://github.com/Youdahe123/youdaheDB/issues/158).
