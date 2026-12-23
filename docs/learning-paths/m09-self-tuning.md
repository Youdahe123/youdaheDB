# M9 · Self-tuning: learn before building

**Purpose:** prepare for [M9 · Self-tuning](https://github.com/Youdahe123/youdaheDB/milestone/9): expose reliable workload stats and safe settings, add workload presets, then let a tuning agent recommend or apply changes with evidence.

## Study path

1. **Measure before prescribing.** Read PostgreSQL's [statistics and monitoring documentation](https://www.postgresql.org/docs/current/monitoring-stats.html). Separate workload observations (read/write mix, value size, cache/filter behavior, compaction debt, latency) from controls (thresholds, concurrency, memory budgets). Define units, update windows, and missing-data behavior.
2. **Database tuning research.** Read Van Aken et al., [*Automatic Database Management System Tuning Through Large-scale Machine Learning* (OtterTune)](https://doi.org/10.1145/3035918.3064029). Focus on the workload-to-knob mapping, objective function, training data, and what the paper actually evaluates; do not assume its learned settings transfer to this engine.
3. **Presets are explicit hypotheses.** For each workload preset, state the workload assumptions, selected settings, expected trade-offs, and rollback conditions. Run the same benchmark suite before/after under repeatable conditions.
4. **Constrain the agent.** Review the M9 issue's requirement that the tuner explain its choices. Expose a typed allowlist of tunables and validation bounds; make recommendations inspectable and reversible. Evaluate against held-out workloads and adversarial/misleading descriptions.

## Before implementation, be able to explain

- Which observable indicates a bottleneck rather than merely correlating with it?
- How does each knob affect write amplification, read amplification, memory, latency, and durability?
- How will noisy measurements, changing workloads, and feedback oscillation be handled?
- What is the default if stats are absent or the agent fails? Can the user inspect, reject, or undo a change?
- What benchmark demonstrates that tuning helps beyond the baseline and across more than one workload?

## Traps to keep visible

An agent cannot tune what the engine cannot measure or safely change. Do not feed unbounded labels or raw user data into a model. Keep model output advisory until validation, guardrails, and rollback are proven. The objective must include tail latency and resource bounds, not just peak throughput.

**Project reading:** [M9 dependency order](https://github.com/Youdahe123/youdaheDB/issues/92), especially [stats/settings](https://github.com/Youdahe123/youdaheDB/issues/89), [presets](https://github.com/Youdahe123/youdaheDB/issues/90), and [tuning agent](https://github.com/Youdahe123/youdaheDB/issues/91).
