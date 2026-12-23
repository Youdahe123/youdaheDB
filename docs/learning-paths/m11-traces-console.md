# M11 · Traces and console: learn before building

**Purpose:** prepare for [M11 · Traces and console](https://github.com/Youdahe123/youdaheDB/milestone/11): per-operation engine traces, traversal spans, propagation over the wire, slow-query logging, shard/leader attribution, and a console backed by real events.

## Study path

1. **Trace structure and propagation.** Read OpenTelemetry's [trace concepts](https://opentelemetry.io/docs/concepts/signals/traces/), [context propagation guide](https://opentelemetry.io/docs/concepts/context-propagation/), and the W3C [Trace Context specification](https://www.w3.org/TR/trace-context/). Define which identifiers are generated locally and which are accepted from a remote caller.
2. **Instrument a request end-to-end.** Start with the roadmap's per-operation engine trace, then add spans for traversal hops, network boundaries, and shard/Raft attribution only when those layers exist. The [M11 issue order](https://github.com/Youdahe123/youdaheDB/issues/111) makes the trace format a foundation for later layers.
3. **Slow queries and useful diagnostics.** Define duration thresholds, sampling, trace retention, query redaction, and how a user can correlate a slow-query record with its trace. A console should display actual persisted/streamed telemetry and make gaps visible.
4. **Fault controls are dangerous capabilities.** Review the console fault-control scope with the M4 simulator and M8 operations in mind. Gate controls behind an explicit development/test mode and authorization; never let a normal production console silently inject faults.

## Before implementation, be able to explain

- Which spans and attributes answer “where was the time spent?” without recording sensitive values?
- How are parent/child relationships preserved across request framing and asynchronous work?
- What happens to context when a request retries or fans out to several shards?
- Which telemetry is sampled or dropped under load, and how is that loss observable?
- How is trace overhead measured, bounded, and disabled?

## Traps to keep visible

High-cardinality labels belong in trace attributes only when safe, not metric labels. A trace ID is correlation metadata, not an authorization token. Avoid collecting raw SQL parameters, keys, documents, passwords, or auth proofs. Instrumentation must not change request correctness or turn a slow telemetry backend into a database outage.

**Project reading:** [M11 dependency order](https://github.com/Youdahe123/youdaheDB/issues/111), [protocol trace issue](https://github.com/Youdahe123/youdaheDB/issues/106), [Prometheus metric conventions](https://prometheus.io/docs/practices/naming/).
