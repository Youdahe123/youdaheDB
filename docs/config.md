# Configuration

`youdahedb-server` takes its settings from three places. Each one overrides the one before it:

1. the built-in defaults;
2. `--config FILE`;
3. flags, wherever they sit on the command line.

The server checks every setting before it opens the data directory or binds the port. A bad one exits with status 2 and says where it came from: `file:line`, the flag, or `default`. `--print-config` prints the effective settings in config-file form and exits without opening anything. `--help` lists every key with its default.

The library takes the same settings: `Engine::open_with_config(&env, &config)` and `Config::server_config()`.

## Flags

| flag | key |
|---|---|
| `--dir PATH` | `storage.dir` |
| `--memtable-size SIZE` | `storage.memtable_size` |
| `--compaction-rate SIZE\|unlimited` | `compaction.rate_limit_per_sec` |
| `--listen IP:PORT` | `server.listen` |
| `--allow-plaintext-remote` | `server.allow_plaintext_remote = true` |
| `--max-connections N` | `server.max_connections` |
| `--memory-budget SIZE` | `server.memory_budget` |

Any other setting goes in the file.

## The file

The file uses a strict subset of TOML:
- `[section]` headers and `key = value` lines
- `#` comments
- double-quoted strings, with the escapes `\"` `\\` `\n` `\t`
- decimal integers, which may have `_` between digits
- `true` and `false`

Anything else TOML allows is an error, not ignored. That covers arrays, inline tables, floats, dates, single-quoted and multi-line strings, and dotted or quoted keys. So are unknown sections, unknown keys, and a key or section given twice, so a typo can't silently fall back to the default. A file over 1 MiB is refused.

Sizes are a byte count (`1048576`) or a string with a binary unit: `"64KiB"`, `"4MiB"`, `"1GiB"`, `"1TiB"`. `KB`, `MB` and similar are refused because half of readers take them as 1000 and half as 1024.

Durations are a string with a unit: `"500ms"`, `"10s"`, `"5m"`, `"1h"`.

`listen` takes an IP address and port (`127.0.0.1:7878`, `[::1]:7878`) or `localhost:PORT`. No other names are looked up, so what the file says is what gets bound.

## Every setting, with its default

This is the output of `youdahedb-server --print-config` with no file and no flags:

```toml
[storage]
# data directory; created if missing
dir = "./data"
# flush the memtable once its keys and values reach this (64KiB..=256MiB); RAM use is about twice this (active + one being flushed)
memtable_size = "4MiB"

[compaction]
# merge L0 into L1 once it holds this many tables (2..=64)
l0_trigger = 4
# writes wait while L0 holds this many tables (above l0_trigger, at most 256)
l0_stop = 12
# size target for L1 (1MiB..=1TiB)
level_base = "10MiB"
# each level's target is this times the one above (2..=100)
level_multiplier = 10
# compaction output table size (64KiB..=level_base)
table_target = "2MiB"
# compaction write rate, "unlimited" or at least 64KiB per second; too low and L0 reaches l0_stop and writes stall
rate_limit_per_sec = "unlimited"

[server]
# IP:PORT or localhost:PORT; port 0 picks a free one
listen = "127.0.0.1:7878"
# listen on a non-loopback address without TLS; until #117 also without auth
allow_plaintext_remote = false
# connections served at once, one thread each (1..=8192)
max_connections = 256
# bytes all connections may hold for requests and SCAN pages (at least two SCAN pages, about 9.3MiB; at most 64GiB); memtables are not counted
memory_budget = "512MiB"
# time from connecting to a complete Hello (1s..=24h)
handshake_timeout = "5s"
# time a connection may sit between requests (1s..=24h)
idle_timeout = "5m"
# time to receive the rest of a frame (1s..=24h)
frame_timeout = "10s"
# time to write a whole response (1s..=24h)
write_timeout = "10s"
```

## What it costs

- **Memory:** about 2 × `memtable_size` in RAM: the active memtable plus one being flushed. Each one also carries the overhead of an ordered map. None of it counts toward `memory_budget`, which covers only network buffers.
- **Rate limit:** a low `rate_limit_per_sec` makes compaction fall behind. L0 then grows to `l0_stop` and writes wait until compaction catches up. At 64 KiB/s, one 4 MiB value takes about a minute to compact.
- **Connections:** each connection gets its own thread, which is why `max_connections` stops at 8192.

## Not configurable

- **fsync:** every acknowledged write is fsynced. There is no setting to skip it, because that would silently give up durability.
- **WAL segment size and group-commit caps:** fixed.
- **Block size:** part of the on-disk format.
- **Passwords:** when authentication lands ([#117](https://github.com/Youdahe123/youdaheDB/issues/117)), the config will name a users file. It will never hold secrets itself, so `--print-config` is always safe to share.
