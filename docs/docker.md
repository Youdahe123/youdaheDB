# Running the server in Docker

**Not released yet.** No image is published, so build it from a checkout ([#125](https://github.com/Youdahe123/youdaheDB/issues/125)). This is one server on one machine; a cluster is [#49](https://github.com/Youdahe123/youdaheDB/issues/49), which isn't built.

```sh
docker build -t youdahedb .
```

## Start it

Make a login first. The password goes in on stdin and is stored as a SCRAM verifier in the volume, never as itself:

```sh
read -rs PASSWORD      # type it; nothing is shown
printf '%s\n' "$PASSWORD" |
  docker run --rm -i -v ydb:/data youdahedb --allow-plaintext-remote --add-user alice
```

Then start the server:

```sh
docker run -d --name ydb -p 127.0.0.1:7878:7878 -v ydb:/data \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  youdahedb --allow-plaintext-remote
```

And use it, with the CLI that is in the image or any client on this machine:

```sh
printf '%s\n' "$PASSWORD" |
  docker exec -i ydb /bin/youdahedb-cli --user alice --password-file - put hello world
```

## What is exposed

The image follows the server's own rules and refuses to start until you have settled both:

- **Traffic isn't encrypted.** The server has no TLS, and a container has to listen on all its addresses to be reached. `--allow-plaintext-remote` says you accept that. Without it the server exits with status 2.
- **Logins are required.** The image expects a users file at `/data/users`. Without one the server exits with status 2. The image passes that path as a flag, so a config file of your own that leaves `users_file` out doesn't turn logins off.

Keep the `127.0.0.1:` in `-p`. With `-p 7878:7878` Docker publishes the port on every address the machine has, often past its firewall, and anyone on the path can read the traffic and take over a session. `--network host` also opens it on every address. To reach it from other machines, put an encrypted tunnel in front (WireGuard, stunnel).

To run with no logins at all, for a throwaway test, you have to ask for it: add `--users-file ""`. An empty shell variable does the same (`--users-file "$UNSET"`), so check the log for "logins required". Every container on the same Docker network can then read and write everything.

## Settings

The image's settings are in [docker/server.toml](../docker/server.toml): data in `/data/db`, logins in `/data/users`, listening on `0.0.0.0:7878`. Change them in either of two ways:

- **Flags** after the image name, which win: `youdahedb --allow-plaintext-remote --memtable-size 16MiB`.
- **Your own file**, mounted in place of the image's. Start from a copy of it: `-v "$PWD/server.toml:/etc/youdahedb/server.toml:ro"`. Its `users_file` has no effect: use the `--users-file` flag to keep logins somewhere other than `/data/users`.

[config.md](config.md) lists every setting. The server reads no environment variables. `--version` and `--help` only work without a config file, so ask for them like this: `docker run --rm --entrypoint /bin/youdahedb-server youdahedb --version`.

## Data, stopping and upgrading

- **Keep the volume.** Everything is in `/data`. Without `-v`, Docker makes an unnamed volume that is easy to lose. Only one container can use a volume's database at a time.
- **The server runs as user 65532**, not root. A new named volume gets the right owner by itself. A folder from the host doesn't: run `sudo chown 65532:65532 FOLDER` first.
- **`docker stop` ends it straight away**, with exit status 143 (stopped by SIGTERM). Every write the server had acknowledged is on disk, as after a crash. It doesn't wait for requests in progress: one that hasn't been answered may or may not have happened.
- **To change logins**, run `--add-user` or `--remove-user` as above, then `docker restart ydb`. The server reads the users file only when it starts.
- **To upgrade**, stop and remove the container, then start the new image on the same volume. Back up first ([backup.md](backup.md)).

## What is in the image

Two static binaries (`youdahedb-server`, `youdahedb-cli`), the config file and [tini](https://github.com/krallin/tini), on an empty base: no shell, no package manager. tini is there because Linux ignores SIGTERM sent to a container's first process unless that process handles it, and the server doesn't. Without it `docker stop` would wait 10 seconds and then kill the server.

CI builds the image for amd64 and arm64 and runs [.github/image-smoke.sh](../.github/image-smoke.sh) on both: under 20 MB, not root, refuses to start open, and `docker stop` in the middle of writes loses none that were acknowledged.
