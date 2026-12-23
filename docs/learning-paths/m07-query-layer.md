# M7 · Query layer: learn before building

**Purpose:** prepare for [M7 · Query layer](https://github.com/Youdahe123/youdaheDB/milestone/7): parse SQL, expose a PostgreSQL-compatible wire protocol, and plan/optimize queries. “PostgreSQL-compatible” must be scoped: wire compatibility is not the same as SQL feature or transaction compatibility.

## Study path

1. **From text to executable plan.** Read PostgreSQL's [parser-stage overview](https://www.postgresql.org/docs/current/parser-stage.html), then trace a statement through tokens, AST, name/type binding, logical plan, physical plan, and execution. Compare with the current [youdaheDB SQL subset](../sql.md). Keep parsing separate from execution and reject unsupported constructs explicitly.
2. **Protocol and real clients.** Read the PostgreSQL [frontend/backend protocol](https://www.postgresql.org/docs/current/protocol.html), including startup, simple and extended query flows, error/ready messages, parameters, and type formats. Test `psql` and at least one driver; a port number alone does not establish compatibility.
3. **Cost-based choices.** Read PostgreSQL's [planner/optimizer guide](https://www.postgresql.org/docs/current/planner-optimizer.html) and Selinger et al., [*Access Path Selection in a Relational Database Management System*](https://doi.org/10.1145/582095.582099). The optimizer compares estimated plan costs; statistics and cardinality estimates often matter more than clever search.
4. **Watch a course.** CMU's [15-445/645 Fall 2024 lecture playlist](https://www.youtube.com/playlist?list=PLSE8ODhjZXjYDBpQnSymaectKjxCy6BYq) includes visual explanations of query execution, indexes, and optimization; use it to visualize the pipeline before implementing it.

## Before implementation, be able to explain

- How do syntax errors differ from binding/type errors and execution errors?
- How are identifiers, quoted strings, placeholders, null semantics, and unsupported syntax represented in the AST?
- Which client protocol messages and startup/authentication flows are required for the first compatibility target?
- What statistics does each candidate plan need, and how will estimates be checked against actual rows?
- What does EXPLAIN need to show for a plan to be diagnosable?

## Traps to keep visible

Never parse SQL with ad hoc string splitting. Bind values as parameters, not interpolated SQL. Do not claim PostgreSQL compatibility based on one successful `psql` connection. Keep execution correct and measurable before pursuing plan quality; a sophisticated optimizer cannot repair incorrect semantics.

**Project reading:** [M7 ordering and rationale](https://github.com/Youdahe123/youdaheDB/issues/57), [SQL subset](../sql.md), [wire protocol](../protocol.md).
