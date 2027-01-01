# Backup and restore

A backup is a folder with a copy of every table in the database, plus a list of them with their checksums. It can be checked without restoring it.

Backups ship after 0.1.9. Until then, build the server from source.

## Back up

With the server stopped:

```sh
youdahedb-server --dir ./data --backup /backups/2026-12-30
```

The folder must be missing or empty. The command flushes what is in memory, copies every table, reads each copy back record by record, and writes the list last. If a table in the database is already damaged, the backup fails and names it, so a bad table can't quietly replace your last good copy.

From Rust, the same thing works on an open database while it is being read and written:

```rust,ignore
let info = db.backup("/backups/2026-12-30")?;
```

It holds every write acknowledged before the call, and may hold some made while it runs. A batch is in it whole or not at all.

**Logins are not in a backup.** They live in the users file (`server.users_file`), outside the data directory. Keep a copy of that too.

**Disk space:** a backup is about the size of the tables. While one runs, tables that a compaction replaces are kept until it ends, so the database itself can take up to twice its size, plus the backup if it is on the same disk.

**Who can read it:** a backup holds all your data and is not encrypted. Its files get your user's normal permissions, so on a shared machine put it in a folder only you can open. It can also hold values you deleted or replaced not long ago: they stay in the tables until a compaction drops them. If one was a secret, treat the backup as still holding it.

## Check

```sh
youdahedb-server --check-backup /backups/2026-12-30
```

Reads everything and compares it with the checksums. It changes nothing. Do this after copying a backup to another machine, and again from time to time: the check made during a backup usually reads from memory, so it can't tell you the backup disk kept its copy.

The checksums catch damage, not tampering: someone who can change a backup can change its list to match. Only restore a backup you trust, and don't let anything change the folder while it is being checked or restored.

## Restore

```sh
youdahedb-server --dir ./restored --restore /backups/2026-12-30
```

`--dir` must be missing or empty: a restore never writes over a database. The whole backup is checked before anything is written. Then start the server on the new directory, with your copy of the users file. Don't start it if the restore was interrupted: one stopped before it copied anything opens as an empty database. Delete the directory and restore again.

## When something goes wrong

| What you see | What to do |
|---|---|
| `database directory is already open` | Stop the server first, or call `Engine::backup` from the program that has it open. |
| `... is not a finished backup: it has no BACKUP file` | The backup was cut short, or the path is wrong. Use another one. |
| `... is not a file` | There is a link to a device, or a pipe, where a file should be. No backup is made like that; don't use it. |
| `... is damaged: it doesn't match its checksum` | The backup changed after it was made. Use another copy. |
| `... can't be backed up`, or `manifest lists ..., which can't be opened` | A table in the database is damaged. Keep your older backups; this one was not made. |
| `... is a restore that never finished` | The restore was interrupted. Delete that directory and run it again. |
| `... is a backup, not a database` | The server was started on a backup folder. Restore it to a new directory first. |
| `... is not empty` after a backup or restore that was killed | Delete the unfinished folder and run it again. |
| `... is in use` | Another backup or restore is writing to that folder. Let it finish, or use another one. |
| `... goes through a folder that doesn't exist` | The path has a `..` after a folder that isn't there. Write it without the `..`. |
| `... is inside the database's own directory` | Pick a folder outside the database, best on another disk. |

## Format

```text
BACKUP                what is in the backup; written last
LOCK                  held while the backup is being written
tables/000007.table   a copy of sst-000007.sst
```

`BACKUP` is text:

```text
youdahedb-backup 1
next 12
log 4
table 7 1 2097311 <sha256>
sha256 <sha256 of the lines above>
```

`next` is the first table number not used yet. `log` is the oldest log segment with writes that aren't in these tables. A table line holds its number, level, size and SHA-256.

## Not yet

Backing up a running server over the network, copying only what changed since the last backup, and restoring to a point in time. They are the next parts of [#48](https://github.com/Youdahe123/youdaheDB/issues/48).
