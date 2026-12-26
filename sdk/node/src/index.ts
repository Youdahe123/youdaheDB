import { openSync, readSync, closeSync, fstatSync, mkdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { Socket, createConnection } from "node:net";
import { connect, ConnectionOptions } from "node:tls";
import { once } from "node:events";
import {
  createHash,
  createHmac,
  randomBytes,
  pbkdf2,
  timingSafeEqual,
} from "node:crypto";
import { promisify } from "node:util";
import { setTimeout as delay } from "node:timers/promises";

export type Document = Record<string, unknown>;
export interface Page<T> {
  rows: [string, T][];
  next: string | null;
}
export interface Pagination {
  after?: string | null;
  limit?: number;
}
export interface SqlResult<T = Document> {
  rows: T[];
  affected: number;
  scanned: number;
}
export interface Options {
  host?: string;
  port?: number;
  user?: string;
  password?: string;
  tls?: boolean | Pick<ConnectionOptions, "ca" | "servername">;
  timeoutMs?: number;
  poolSize?: number;
  attempts?: number;
}
export interface Traversal {
  truncated: boolean;
  reason: number;
  stopped_at: number | null;
  visits: number;
  max_visits: number;
  max_results: number;
  timeout_ms: number;
  max_result_bytes: number;
  hops: {
    rows: number;
    bytes: number;
    new_nodes: number;
    filtered: number;
    elapsed_us: number;
  }[];
  paths: { nodes: string[]; steps: { label: string; direction: number }[] }[];
}
/** One operation of `Client.batch`. */
export type BatchOp =
  | readonly ["put", key: string, value: string]
  | readonly ["delete", key: string]
  | readonly ["upsert", collection: string, id: string, doc: Document]
  | readonly ["delete_doc", collection: string, id: string];
export class DatabaseError extends Error {
  constructor(
    public code: number,
    message: string,
  ) {
    super(message);
  }
}
export class ProtocolError extends Error {}
const cat = (...parts: Buffer[]) => Buffer.concat(parts);
const byte = (n: number) => Buffer.from([n]);
function u(n: number) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n);
  return b;
}
function str(text: string) {
  const b = Buffer.from(text, "utf8");
  return cat(u(b.length), b);
}
const strings = (...args: string[]) => cat(...args.map(str));
const opt = (v?: string | null) => (v == null ? byte(0) : cat(byte(1), str(v)));
function json(v: unknown): string {
  const text = JSON.stringify(v, (_, x) => {
    if (typeof x === "number" && !Number.isFinite(x))
      throw new TypeError("non-finite number");
    return x;
  });
  if (text === undefined) throw new TypeError("expected JSON value");
  return text;
}
function count(n: number, max = 1000) {
  if (!Number.isInteger(n) || n < 1 || n > max)
    throw new RangeError("expected integer from 1 to " + max);
  return n;
}
const page = ({ after, limit = 100 }: Pagination = {}) =>
  cat(opt(after), u(count(limit)));
const MAX_BATCH = 10000;
// the body of a WRITE_BATCH: a count, then each operation's tag and fields
function batchBody(ops: readonly BatchOp[]) {
  if (ops.length > MAX_BATCH)
    throw new RangeError("a batch takes at most " + MAX_BATCH + " operations");
  const parts = [u(ops.length)];
  ops.forEach((op, i) => {
    const wants = { put: 3, delete: 2, upsert: 4, delete_doc: 3 };
    if (!Object.hasOwn(wants, op[0]) || op.length !== wants[op[0]])
      throw new TypeError(
        "batch op " + i + ": use [put, key, value], [delete, key], " +
          "[upsert, collection, id, doc] or [delete_doc, collection, id]",
      );
    if (op[0] === "put") parts.push(byte(1), strings(op[1], op[2]));
    else if (op[0] === "delete") parts.push(byte(2), str(op[1]));
    else if (op[0] === "upsert")
      parts.push(byte(3), strings(op[1], op[2], json(op[3])));
    else parts.push(byte(4), strings(op[1], op[2]));
  });
  return cat(...parts);
}
const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
class Reader {
  pos = 0;
  constructor(private data: Buffer) {}
  take(n: number) {
    const start = this.pos;
    this.pos += n;
    if (this.pos > this.data.length)
      throw new ProtocolError("truncated response");
    return this.data.subarray(start, this.pos);
  }
  num() {
    return this.take(4).readUInt32LE();
  }
  long() {
    return Number(this.take(8).readBigUInt64LE());
  }
  one() {
    return this.take(1)[0];
  }
  string() {
    return utf8.decode(this.take(this.num()));
  }
  flag() {
    const b = this.one();
    if (b > 1) throw new ProtocolError("invalid flag");
    return b === 1;
  }
  optional() {
    return this.flag() ? this.string() : null;
  }
  done() {
    if (this.pos !== this.data.length)
      throw new ProtocolError("trailing bytes");
  }
  many<T>(max: number, f: () => T) {
    const n = this.num();
    if (n > max) throw new ProtocolError("invalid count");
    return Array.from({ length: n }, f);
  }
  traversal(): Traversal {
    const truncated = this.flag(),
      reason = this.one(),
      hasDepth = this.flag(),
      depth = this.num();
    return {
      truncated,
      reason,
      stopped_at: hasDepth ? depth : null,
      visits: this.long(),
      max_visits: this.num(),
      max_results: this.num(),
      timeout_ms: this.num(),
      max_result_bytes: this.num(),
      hops: this.many(16, () => ({
        rows: this.num(),
        bytes: this.long(),
        new_nodes: this.num(),
        filtered: this.num(),
        elapsed_us: this.long(),
      })),
      paths: this.many(1000, () => {
        const nodes = this.many(17, () => this.string());
        if (!nodes.length) throw new ProtocolError("empty path");
        return {
          nodes,
          steps: nodes
            .slice(1)
            .map(() => ({ label: this.string(), direction: this.one() })),
        };
      }),
    };
  }
}

const mac = (key: Buffer, msg: string) =>
  createHmac("sha256", key).update(msg).digest();
const derive = promisify(pbkdf2);
class Connection {
  private input: AsyncIterator<Buffer>;
  private rest: Buffer = Buffer.alloc(0);
  /** The protocol version agreed on at login. */
  version = 0;
  constructor(readonly socket: Socket) {
    socket.on("error", () => {}); // the iterator rejects the outstanding read
    this.input = socket[Symbol.asyncIterator]();
  }
  private async read(n: number) {
    const result = Buffer.allocUnsafe(n);
    let offset = 0;
    while (offset < n) {
      if (!this.rest.length) {
        const part = await this.input.next();
        if (part.done) throw new Error("connection closed");
        this.rest = part.value;
      }
      const length = Math.min(this.rest.length, n - offset);
      this.rest.copy(result, offset, 0, length);
      this.rest = this.rest.subarray(length);
      offset += length;
    }
    return result;
  }
  send(kind: number, id: number, body: Buffer) {
    if (body.length > 4259840 + 250) throw new RangeError("request too large");
    this.socket.write(
      cat(u(body.length + 6), byte(kind), byte(0), u(id), body),
    );
  }
  async receive(kind: number, id: number, handshake = false) {
    const header = await this.read(10),
      size = header.readUInt32LE();
    if (size < 6 || size > (handshake ? 4096 : 4326400) || header[5])
      throw new ProtocolError("invalid frame");
    const r = new Reader(await this.read(size - 6));
    if (header[4] === 255)
      throw new DatabaseError(r.take(2).readUInt16LE(), r.string());
    if (header[4] !== kind || header.readUInt32LE(6) !== id)
      throw new ProtocolError("unexpected response");
    return r;
  }
  async login(user?: string, password?: string) {
    this.send(
      1,
      1,
      cat(
        Buffer.from("YDB\0"),
        Buffer.from([3, 0, 4, 0]),
        u(0),
        str(user ? "SCRAM-SHA-256" : "NONE"),
      ),
    );
    if (user) {
      const nonce = randomBytes(24).toString("hex");
      const first = "n=" + user + ",r=" + nonce;
      this.send(7, 2, str("n,," + first));
      const r = await this.receive(135, 2, true),
        challenge = r.string();
      r.done();
      const m =
        /^r=([!-+\x2d-~]{19,288}),s=([A-Za-z0-9+/=]+),i=([0-9]{1,8})$/.exec(
          challenge,
        );
      if (
        !m ||
        !m[1].startsWith(nonce) ||
        m[1].length <= nonce.length ||
        +m[3] < 4096 ||
        +m[3] > 1000000
      )
        throw new ProtocolError("invalid SCRAM challenge");
      const salted = await derive(
        password!,
        Buffer.from(m[2], "base64"),
        +m[3],
        32,
        "sha256",
      );
      const final = "c=biws,r=" + m[1],
        auth = [first, challenge, final].join(",");
      const key = mac(salted, "Client Key"),
        sig = mac(createHash("sha256").update(key).digest(), auth);
      const proof = Buffer.from(key.map((x, i) => x ^ sig[i]));
      this.send(7, 3, str(final + ",p=" + proof.toString("base64")));
      const server = await this.receive(135, 3, true);
      const expected = Buffer.from(
        "v=" + mac(mac(salted, "Server Key"), auth).toString("base64"),
      );
      const actual = Buffer.from(server.string());
      server.done();
      if (
        actual.length !== expected.length ||
        !timingSafeEqual(actual, expected)
      )
        throw new ProtocolError("server signature mismatch");
    }
    const r = await this.receive(129, 1, true);
    this.version = r.take(2).readUInt16LE();
    if (![3, 4].includes(this.version) || r.num() !== 0)
      throw new ProtocolError("expected protocol v3 or v4");
    r.done();
  }
}

export const OLD_SERVER =
  "batch() needs a newer youdaheDB server: update it and try again";
export const NOT_RUNNING = "youdaheDB isn't running — open the app";
export const NOT_INSTALLED = "Install or open the youdaheDB app";
export const DAMAGED = "the desktop login file is damaged, reopen the app";
export const OLD_APP = "Update the youdaheDB app or pass the port from Status";
const MAX_FILE = 64 * 1024;

/**
 * Where the desktop app keeps its login (and, from 0.1.5, its port): Tauri's
 * app_data_dir for the app's identifier.
 */
export function desktopPath() {
  const base =
    process.platform === "win32"
      ? process.env.APPDATA || join(homedir(), "AppData", "Roaming")
      : process.platform === "darwin"
        ? join(homedir(), "Library", "Application Support")
        : process.env.XDG_DATA_HOME || join(homedir(), ".local", "share");
  return join(base, "dev.youdahedb.desktop", "credential.json");
}

const validPort = (p: unknown): p is number =>
  Number.isSafeInteger(p) && (p as number) >= 1 && (p as number) <= 65535;
const nonEmpty = (s: unknown): s is string => typeof s === "string" && s !== "";

type Saved = { user: string; password: string; port?: unknown };

/** The login file with a valid user and password, or a clear Error. */
function readDesktopFile(): Saved {
  let fd: number;
  try {
    fd = openSync(desktopPath(), "r");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT")
      throw Object.assign(new Error(NOT_INSTALLED, { cause: error }), {
        code: "ENOENT",
      });
    throw error;
  }
  let text: string;
  try {
    const st = fstatSync(fd);
    // Windows has no mode bits; the app-data folder is per user there
    if (process.platform !== "win32" && st.mode & 0o077)
      throw new Error("desktop login must be private");
    const buf = Buffer.alloc(MAX_FILE + 1);
    let n = 0;
    for (let r; n < buf.length && (r = readSync(fd, buf, n, buf.length - n, null)) > 0; )
      n += r;
    if (n > MAX_FILE) throw new Error(DAMAGED);
    text = buf.toString("utf8", 0, n);
  } finally {
    closeSync(fd);
  }
  let saved: unknown;
  try {
    saved = JSON.parse(text);
  } catch {
    throw new Error(DAMAGED);
  }
  if (typeof saved !== "object" || saved === null || Array.isArray(saved))
    throw new Error(DAMAGED);
  const { user, password } = saved as Record<string, unknown>;
  if (!nonEmpty(user) || !nonEmpty(password)) throw new Error(DAMAGED);
  return saved as Saved;
}

function savedPort(saved: Saved) {
  if (saved.port === undefined || saved.port === null) throw new Error(OLD_APP);
  if (!validPort(saved.port)) throw new Error(DAMAGED);
  return saved.port;
}

const WELCOME =
  "welcome to youdaheDB. go build some cool sh*t.\n" +
  "  docs:     https://youdahedb.dev/sdk.html\n" +
  "  feedback: https://youdahedb.dev/feedback.html\n" +
  "  (shown once. YOUDAHEDB_NO_WELCOME=1 hides it)\n";

/**
 * Greets a person the first time this computer uses the SDK. Only in an
 * interactive terminal, never in CI, and on stderr so program output is
 * untouched. A marker file remembers it; any error just skips it.
 */
function welcomeOnce() {
  try {
    const env = process.env;
    if (env.YOUDAHEDB_NO_WELCOME || env.CI || !process.stderr.isTTY) return;
    const base =
      process.platform === "win32"
        ? env.APPDATA || join(homedir(), "AppData", "Roaming")
        : env.XDG_CONFIG_HOME || join(homedir(), ".config");
    const folder = join(base, "youdahedb");
    mkdirSync(folder, { recursive: true });
    // "wx": whichever process creates the marker is the one that prints
    closeSync(openSync(join(folder, "welcomed"), "wx", 0o600));
    process.stderr.write(WELCOME);
  } catch {
    // already shown, or nowhere to remember it: stay quiet
  }
}

export class Client {
  /**
   * The desktop app's local server, with its private login and the port
   * the app saved. Pass `port` only to override it.
   */
  static desktop(port?: number) {
    if (port !== undefined) count(port, 65535);
    const saved = readDesktopFile();
    const client = new Client({
      host: "127.0.0.1",
      port: port ?? savedPort(saved),
      user: saved.user,
      password: saved.password,
    });
    // "file": the port came from the app, so a restart's new one is found
    client.#desktop = port === undefined ? "file" : "port";
    return client;
  }
  #desktop: false | "file" | "port" = false;
  private free: Connection[] = [];
  private waiters = new Set<() => void>();
  private used = 0;
  private closed = false;
  private timeout: number;
  private size: number;
  private attempts: number;
  #options: Options;
  constructor(options: Options = {}) {
    this.#options = { ...options };
    const { user, password } = options;
    if (
      (user === undefined) !== (password === undefined) ||
      (user !== undefined && !/^[A-Za-z0-9_.][A-Za-z0-9_.-]{0,63}$/.test(user))
    )
      throw new TypeError("supply a valid user and password together");
    this.timeout = count(options.timeoutMs ?? 10000, 2147483647);
    this.size = count(options.poolSize ?? 4);
    this.attempts = count(options.attempts ?? 3, 10);
    welcomeOnce();
  }
  close() {
    this.closed = true;
    for (const c of this.free) c.socket.destroy();
    this.free = [];
    for (const wake of this.waiters) wake();
  }
  private async acquire() {
    while (this.used >= this.size && !this.closed) {
      await new Promise<void>((resolve, reject) => {
        const wake = () => {
          clearTimeout(timer);
          this.waiters.delete(wake);
          resolve();
        };
        const timer = setTimeout(() => {
          this.waiters.delete(wake);
          reject(new Error("pool checkout timed out"));
        }, this.timeout);
        this.waiters.add(wake);
      });
    }
    if (this.closed) throw new Error("client closed");
    this.used++;
  }
  /** Takes the app's current port and login; true if the port moved. */
  #reread() {
    try {
      const saved = readDesktopFile();
      const port = savedPort(saved);
      if (port === this.#options.port) return false;
      this.#options = {
        ...this.#options,
        port,
        user: saved.user,
        password: saved.password,
      };
      return true;
    } catch {
      return false;
    }
  }
  private async open(again = true): Promise<Connection> {
    const {
      host = "127.0.0.1",
      port = 7878,
      tls,
      user,
      password,
    } = this.#options;
    const socket = tls
      ? connect({
          host,
          port,
          servername: typeof tls === "object" ? (tls.servername ?? host) : host,
          ca: typeof tls === "object" ? tls.ca : undefined,
          rejectUnauthorized: true,
        })
      : createConnection({ host, port });
    socket.setTimeout(this.timeout, () =>
      socket.destroy(new Error("socket timed out")),
    );
    const c = new Connection(socket);
    try {
      try {
        await once(socket, tls ? "secureConnect" : "connect");
      } catch (error) {
        if (
          !this.#desktop ||
          (error as NodeJS.ErrnoException).code !== "ECONNREFUSED"
        )
          throw error;
        // the app may have restarted on a new port: read it once more
        if (again && this.#desktop === "file" && this.#reread()) {
          socket.destroy();
          try {
            return await this.open(false);
          } catch (e) {
            if ((e as NodeJS.ErrnoException).code !== "ECONNREFUSED") throw e;
          }
        }
        throw Object.assign(new Error(NOT_RUNNING, { cause: error }), {
          code: "ECONNREFUSED",
        });
      }
      await c.login(user, password);
      return c;
    } catch (error) {
      socket.destroy();
      throw error;
    }
  }
  private async request<T = void>(
    kind: number,
    data = Buffer.alloc(0) as Buffer,
    want = 132,
  ): Promise<T> {
    await this.acquire();
    let c = this.free.pop();
    try {
      for (let i = 1; ; i++) {
        let sent = false;
        try {
          if (!c || c.socket.destroyed) c = await this.open();
          if (kind === 8 && c.version < 4) throw new ProtocolError(OLD_SERVER);
          sent = true;
          c.send(kind, 4, data);
          const r = await c.receive(want, 4);
          let result: unknown;
          if (want === 131) {
            const v = r.optional();
            result = v === null || kind === 3 ? v : JSON.parse(v);
          } else if (want === 134) {
            const rows = r.many(1000, () => {
              const k = r.string(),
                v = r.string();
              return [k, kind === 6 ? v : v ? JSON.parse(v) : null];
            });
            result = { rows, next: r.optional() };
          } else if (want === 136) result = r.traversal();
          r.done();
          return result as T;
        } catch (error) {
          c?.socket.destroy();
          c = undefined;
          const retry =
            error instanceof DatabaseError
              ? [8, 9].includes(error.code)
              : !(
                  error instanceof ProtocolError ||
                  error instanceof TypeError ||
                  error instanceof RangeError ||
                  error instanceof SyntaxError
                );
          if (
            !retry ||
            i >= this.attempts ||
            this.closed ||
            (sent && [16, 24, 25, 48].includes(kind))
          )
            throw error;
          await delay(Math.min(50 * 2 ** (i - 1), 1000));
        }
      }
    } finally {
      if (c) {
        if (this.closed) c.socket.destroy();
        else this.free.push(c);
      }
      this.used--;
      this.waiters.values().next().value?.();
    }
  }
  async ping() {
    await this.request(2, Buffer.alloc(0), 130);
    return true;
  }
  sql<T = Document>(statement: string, params: readonly unknown[] = []) {
    return this.request<SqlResult<T>>(
      48,
      strings(statement, json(params)),
      131,
    );
  }
  get(key: string) {
    return this.request<string | null>(3, str(key), 131);
  }
  put(key: string, value: string) {
    return this.request(4, strings(key, value));
  }
  delete(key: string) {
    return this.request(5, str(key));
  }
  scan(start?: string, end?: string, limit = 100) {
    return this.request<Page<string>>(
      6,
      cat(opt(start), opt(end), u(count(limit))),
      134,
    );
  }
  /**
   * Writes many keys and documents at once: all of them or none. They apply
   * in order, with one disk sync for the whole batch, so this is far faster
   * than one call each. At most 10,000 operations and about 4 MiB. An error
   * like "batch op 17 ..." counts from 0 and means nothing was written.
   * After a lost connection the batch is sent again, like a put, which can
   * overwrite a newer value from another client.
   */
  async batch(ops: readonly BatchOp[]) {
    if (ops.length) await this.request(8, batchBody(ops));
  }
  insert(coll: string, id: string, doc: Document) {
    return this.request(16, strings(coll, id, json(doc)));
  }
  getDoc<T = Document>(coll: string, id: string) {
    return this.request<T | null>(17, strings(coll, id), 131);
  }
  replace(coll: string, id: string, doc: Document) {
    return this.request(18, strings(coll, id, json(doc)));
  }
  upsert(coll: string, id: string, doc: Document) {
    return this.request(19, strings(coll, id, json(doc)));
  }
  patch(coll: string, id: string, doc: Document) {
    return this.request<Document>(20, strings(coll, id, json(doc)), 131);
  }
  deleteDoc(coll: string, id: string) {
    return this.request(21, strings(coll, id));
  }
  docs<T = Document>(coll: string, p?: Pagination) {
    return this.request<Page<T>>(22, cat(str(coll), page(p)), 134);
  }
  collections(p?: Pagination) {
    return this.request<Page<null>>(23, page(p), 134);
  }
  createIndex(coll: string, path: string) {
    return this.request(24, strings(coll, path));
  }
  dropIndex(coll: string, path: string) {
    return this.request(25, strings(coll, path));
  }
  indexes(coll: string) {
    return this.request<Page<{ state: string; reason?: string }>>(
      26,
      str(coll),
      134,
    );
  }
  find<T = Document>(
    coll: string,
    path: string,
    value: unknown,
    p?: Pagination,
  ) {
    return this.request<Page<T>>(
      27,
      cat(strings(coll, path), byte(0), str(json(value)), page(p)),
      134,
    );
  }
  findRange<T = Document>(
    coll: string,
    path: string,
    p: Pagination & {
      lower?: unknown;
      upper?: unknown;
      lowerInclusive?: boolean;
      upperInclusive?: boolean;
    },
  ) {
    const bound = (x: unknown, inclusive: boolean) =>
      cat(opt(x === undefined ? null : json(x)), byte(+inclusive));
    return this.request<Page<T>>(
      27,
      cat(
        strings(coll, path),
        byte(1),
        bound(p.lower, p.lowerInclusive ?? true),
        bound(p.upper, p.upperInclusive ?? false),
        page(p),
      ),
      134,
    );
  }
  addNode(graph: string, id: string, props: Document = {}) {
    return this.request(32, strings(graph, id, json(props)));
  }
  node(graph: string, id: string) {
    return this.request<Document | null>(33, strings(graph, id), 131);
  }
  removeNode(graph: string, id: string) {
    return this.request(34, strings(graph, id));
  }
  addEdge(
    graph: string,
    src: string,
    label: string,
    dst: string,
    props: Document = {},
  ) {
    return this.request(35, strings(graph, src, label, dst, json(props)));
  }
  edge(graph: string, src: string, label: string, dst: string) {
    return this.request<Document | null>(
      36,
      strings(graph, src, label, dst),
      131,
    );
  }
  removeEdge(graph: string, src: string, label: string, dst: string) {
    return this.request(37, strings(graph, src, label, dst));
  }
  neighbours(
    graph: string,
    id: string,
    p: Pagination & { direction?: "in" | "out"; label?: string } = {},
  ) {
    return this.request<Page<Document | null>>(
      38,
      cat(
        strings(graph, id),
        byte(p.direction === "in" ? 1 : 0),
        opt(p.label),
        page(p),
      ),
      134,
    );
  }
  graphs(p?: Pagination) {
    return this.request<Page<null>>(39, page(p), 134);
  }
  nodes(graph: string, p?: Pagination) {
    return this.request<Page<Document>>(40, cat(str(graph), page(p)), 134);
  }
  traverse(
    graph: string,
    start: string,
    depth = 1,
    p: {
      direction?: "out" | "in" | "both";
      label?: string;
      limit?: number;
      mode?: "bfs" | "khop";
    } = {},
  ) {
    count(depth, 16);
    const hop = cat(
      byte(["out", "in", "both"].indexOf(p.direction ?? "out")),
      opt(p.label),
    );
    return this.request<Traversal>(
      41,
      cat(
        strings(graph, start),
        byte(depth),
        ...Array(depth).fill(hop),
        byte(p.mode === "khop" ? 0 : 1),
        byte(0),
        u(0),
        u(count(p.limit ?? 100)),
        u(0),
        u(0),
      ),
      136,
    );
  }
}
