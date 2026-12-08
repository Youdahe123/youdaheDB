/* Measured: 25 runs of tests/crash_recovery.rs (release build). Each run
 * SIGKILLs a writer mid-write, reopens, and asserts every acknowledged key
 * comes back with the right value; a run fails on any loss. Regenerate by
 * running the test in a loop and summing its "acked N keys" lines. */
window.YDB_CRASH = { cycles: 25, acked: 10533, recovered: 10533, lost: 0, sha: '09fb4bb', date: '2026-12-06' };
