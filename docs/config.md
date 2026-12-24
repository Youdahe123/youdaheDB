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
| `--users-file PATH` | `server.users_file` |
| `--memory-budget SIZE` | `server.memory_budget` |
| `--log-level LEVEL` | `log.level` |

Any other setting goes in the file.

## The file

The file uses a strict subset of TOML:
- `[section]` headers and `key = value` lines
- `#` comments
- double-quoted strings, with the escapes `\"` `\\` `\n` `\t`
  (so a Windows path is `"C:\\data"` or `"C:/data"`)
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
# listen on a non-loopback address without TLS (traffic and sessions can be read and taken over on the path)
allow_plaintext_remote = false
# users who must log in with SCRAM-SHA-256 (made with --add-user; mode 0600); "" means no authentication
users_file = ""
# with users: connections still logging in, at most (1..=8192; max_connections still applies)
max_unauthenticated = 64
# with users: connections logging in from one IPv4 address or IPv6 /64 (1..=8192; the lower cap applies)
max_unauthenticated_per_ip = 8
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

[log]
# lowest level written: "error", "warn", "info" or "debug"
level = "info"
# "text" (key=value) or "json" (one object per line)
format = "text"
```

## What it costs

- **Memory:** about 2 × `memtable_size` in RAM: the active memtable plus one being flushed. Each one also carries the overhead of an ordered map. None of it counts toward `memory_budget`, which covers only network buffers.
- **Rate limit:** a low `rate_limit_per_sec` makes compaction fall behind. L0 then grows to `l0_stop` and writes wait until compaction catches up. At 64 KiB/s, one 4 MiB value takes about a minute to compact.
- **Connections:** each connection gets its own thread, which is why `max_connections` stops at 8192.

## Not configurable

- **fsync:** every acknowledged write is fsynced. There is no setting to skip it, because that would silently give up durability.
- **Failed fsync:** the write returns an error, and so does every write after it until the database is reopened. After that, the failed write is either there and durable, or gone. This can't help with a drive that reports a flush it didn't do, or one that loses data it already stored.
- **Disk space to open:** opening writes a new copy of the newest log, usually about 1 MiB and at most about 18 MiB. On a full disk the open fails, changes nothing and says how much it needs.
- **WAL segment size and group-commit caps:** fixed.
- **Block size:** part of the on-disk format.
- **Passwords:** the config only names the users file ([#117](https://github.com/Youdahe123/youdaheDB/issues/117)). It never holds secrets itself, so `--print-config` is always safe to share.
- **Iterations:** every user shares one count, fixed when the users file is created (`--iterations`, 100,000 by default), so the count can't reveal which names exist.

## Users

```
$ printf '%s\n' "$PASSWORD" | youdahedb-server --users-file users --add-user alice
$ printf '%s\n' "$PASSWORD" | youdahedb-server --users-file users --add-user agent --read-only
$ youdahedb-server --users-file users --remove-user alice
```

- **The password** is the first line of stdin. std can't turn off terminal echo, so pipe it in rather than typing it.
- **Iterations:** the first `--add-user` creates the file. `--iterations N` sets its count then: 4,096 to 1,000,000, with 100,000 the default. Clients run PBKDF2 at every login and must finish within the 5 s handshake.
- **Read-only users** ([#129](https://github.com/Youdahe123/youdaheDB/issues/129)): `--read-only` marks the user so. The server refuses every request from it that writes (PUT, DELETE, document writes, index create and drop, graph adds and removes) with `READ_ONLY`, without running it. Use one for AI agents ([mcp.md](mcp.md)). `--add-user` without `--read-only` makes the user read-write, even one that was read-only. In the file, a read-only user's line ends in `:ro`; files from before this still load.
- **Writes** go to a private temp file, then fsync and rename, so a crash never leaves a half-written file.
- **The server reads the file once**, at start. Restart it to pick up changes.
- **It refuses to start** if group or others can read the file (anything other than `chmod 600`). Its verifiers plus one sniffed login are enough to impersonate a user.
- **No users:** a users file with none means nobody can log in.
