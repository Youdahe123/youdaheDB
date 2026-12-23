# M8 · Production readiness: learn before building

**Purpose:** prepare for [M8 · Production readiness](https://github.com/Youdahe123/youdaheDB/milestone/8): logs, metrics, traces, backup/restore, container packaging, and operator documentation. The test is whether someone other than the author can diagnose and recover the system.

## Study path

1. **Three observability signals.** Read the [Prometheus overview](https://prometheus.io/docs/introduction/overview/) and [data-model guide](https://prometheus.io/docs/concepts/data_model/), then OpenTelemetry's [overview](https://opentelemetry.io/docs/what-is-opentelemetry/) and [distributed tracing concepts](https://opentelemetry.io/docs/concepts/signals/traces/). Logs explain events, metrics show aggregate behavior, and traces connect a request across layers; none replaces the others.
2. **Backup is a recovery procedure.** Read PostgreSQL's [continuous archiving and point-in-time recovery guide](https://www.postgresql.org/docs/current/continuous-archiving.html). Write down consistency point, file/WAL coverage, retention, restore ordering, verification, and RPO/RTO. Then actually restore to a fresh directory.
3. **Packaging and operations.** Read Docker's [multi-stage build guide](https://docs.docker.com/build/building/multi-stage/) and [Compose documentation](https://docs.docker.com/compose/). Understand persistent volumes, health checks, signal forwarding, resource limits, and secret injection.
4. **Make it operable.** Review [the milestone roadmap](https://github.com/Youdahe123/youdaheDB/issues/58) and write the runbook before the feature: startup, health, common alerts, disk-full behavior, safe shutdown, backup, restore, and upgrade/rollback.

## Before implementation, be able to explain

- Which bounded metric dimensions answer operational questions without creating unbounded time series?
- How is a trace ID propagated, and how are credentials, document values, or other sensitive fields excluded?
- Does a successful backup restore to a usable, consistent database? How is that verified automatically?
- What does the container do on SIGTERM, and how does it persist data across replacement?
- Which signals and thresholds should alert an operator before requests fail?

## Traps to keep visible

Metrics labels must not include per-user or per-key values. A backup that has never been restored is an untested assumption. Avoid logging raw payloads and secrets. Containers are not disposable if the data directory is ephemeral; document the persistent-volume and recovery contract.

**Project reading:** [M8 build order](https://github.com/Youdahe123/youdaheDB/issues/58), [project configuration](../config.md), [release process](../RELEASING.md).
