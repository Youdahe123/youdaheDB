//! A pool of [`Client`] connections shared between threads.

use std::net::{SocketAddr, ToSocketAddrs};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::{lock, resolve, Client, Error, Options, Page, Result};

/// Up to `size` connections, opened on demand and reused.
///
/// ```
/// # use youdaheDB::{Engine, server::{Server, ServerConfig}, env::std_env};
/// # let dir = std::env::temp_dir().join(format!("ydb-doc-pool-{}", std::process::id()));
/// # let engine = Engine::open(dir.to_str().unwrap()).unwrap();
/// # let server = Server::start(engine, &std_env(), ServerConfig {
/// #     listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() }).unwrap();
/// # let addr = server.local_addr();
/// use youdaheDB::client::{Options, Pool};
///
/// let pool = Pool::new(addr, Options::new(), 4)?;
/// let workers: Vec<_> = (0..8)
///     .map(|i| {
///         let pool = pool.clone();
///         std::thread::spawn(move || pool.put(&format!("k{i}"), "v"))
///     })
///     .collect();
/// for w in workers {
///     w.join().unwrap()?;
/// }
/// assert_eq!(pool.get("k3")?.as_deref(), Some("v"));
///
/// // several requests on one connection
/// let mut conn = pool.checkout()?;
/// conn.put("a", "1")?;
/// conn.delete("a")?;
/// # drop(conn);
/// # server.shutdown();
/// # drop(server);
/// # let _ = std::fs::remove_dir_all(&dir);
/// # Ok::<(), youdaheDB::client::Error>(())
/// ```
#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

struct Inner {
    addrs: Vec<SocketAddr>,
    opts: Options,
    size: usize,
    state: Mutex<State>,
    freed: Condvar,
}

struct State {
    // newest last
    idle: Vec<(Client, Duration)>,
    // connections that exist or are being opened, idle or checked out
    open: usize,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = lock(&self.inner.state);
        f.debug_struct("Pool")
            .field("addrs", &self.inner.addrs)
            .field("size", &self.inner.size)
            .field("open", &st.open)
            .field("idle", &st.idle.len())
            .finish()
    }
}

impl Pool {
    /// A pool of at most `size` connections (at least 1). Nothing connects
    /// until the first checkout.
    pub fn new(addr: impl ToSocketAddrs, opts: Options, size: usize) -> Result<Pool> {
        Ok(Pool {
            inner: Arc::new(Inner {
                addrs: resolve(addr)?,
                opts,
                size: size.max(1),
                state: Mutex::new(State {
                    idle: Vec::new(),
                    open: 0,
                }),
                freed: Condvar::new(),
            }),
        })
    }

    /// Connections open now, idle or checked out.
    pub fn open(&self) -> usize {
        lock(&self.inner.state).open
    }

    /// A connection for this thread's exclusive use, returned to the pool
    /// when dropped. Waits up to the checkout timeout for one to be free,
    /// then fails with [`Error::PoolExhausted`]. Opening a new connection
    /// (with its retries) isn't counted against that timeout.
    pub fn checkout(&self) -> Result<PooledClient> {
        let inner = &self.inner;
        let env = &inner.opts.env;
        let deadline = super::later(env.now(), inner.opts.checkout_timeout);
        let mut st = lock(&inner.state);
        loop {
            let now = env.now();
            while let Some((c, since)) = st.idle.pop() {
                if c.is_connected() && now.saturating_sub(since) <= inner.opts.max_idle {
                    return Ok(self.wrap(c));
                }
                // the server may be about to close it: open a fresh one
                st.open -= 1;
            }
            if st.open < inner.size {
                st.open += 1;
                drop(st);
                // gives the slot back if connecting fails or panics
                let slot = Slot(inner);
                let c = Client::connect_with(inner.addrs.as_slice(), inner.opts.clone())?;
                std::mem::forget(slot);
                return Ok(self.wrap(c));
            }
            if now >= deadline {
                return Err(Error::PoolExhausted);
            }
            st = inner
                .freed
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn wrap(&self, c: Client) -> PooledClient {
        PooledClient {
            client: Some(c),
            pool: self.inner.clone(),
        }
    }

    pub fn ping(&self) -> Result<()> {
        self.checkout()?.ping()
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        self.checkout()?.get(key)
    }

    /// [`Client::write`] on a pooled connection.
    pub fn write(&self, batch: &super::Batch) -> Result<()> {
        self.checkout()?.write(batch)
    }

    pub fn put(&self, key: &str, value: &str) -> Result<()> {
        self.checkout()?.put(key, value)
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.checkout()?.delete(key)
    }

    /// One page; see [`Client::scan_page`]. For every row, check out a
    /// connection and use [`Client::scan`].
    pub fn scan_page(&self, start: Option<&str>, end: Option<&str>, limit: u32) -> Result<Page> {
        self.checkout()?.scan_page(start, end, limit)
    }
}

// a reserved `open` count, released unless forgotten
struct Slot<'a>(&'a Inner);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).open -= 1;
        self.0.freed.notify_one();
    }
}

/// A checked-out connection: use it as a [`Client`]. Dropping it returns
/// it to the pool, unless it failed or was dropped mid-request, in which
/// case it is closed and its slot freed.
pub struct PooledClient {
    client: Option<Client>,
    pool: Arc<Inner>,
}

impl Deref for PooledClient {
    type Target = Client;
    fn deref(&self) -> &Client {
        self.client.as_ref().expect("present until drop")
    }
}

impl DerefMut for PooledClient {
    fn deref_mut(&mut self) -> &mut Client {
        self.client.as_mut().expect("present until drop")
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let Some(c) = self.client.take() else { return };
        let reuse = c.is_connected() && !std::thread::panicking();
        let now = self.pool.opts.env.now();
        let mut st = lock(&self.pool.state);
        if reuse {
            st.idle.push((c, now));
        } else {
            st.open -= 1;
            drop(st);
            drop(c);
        }
        self.pool.freed.notify_one();
    }
}
