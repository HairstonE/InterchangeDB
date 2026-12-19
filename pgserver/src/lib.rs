//! Postgres wire protocol front door for InterchangeDB, built on `pgwire`.
//!
//! `Server` accepts TCP connections. Each connection gets its own engine
//! `Session` over one shared database. This slice has startup with trust
//! authentication and the simple query protocol (one statement per message).

mod convert;
mod handlers;

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use interchangedb::preset::{open_scratch_in, EngineKind, OpenDb, Preset};
use interchangedb::wal::SyncMode;
use pgwire::api::{auth, query, PgWireServerHandlers};
use pgwire::tokio::process_socket;
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::Semaphore;

/// Open the server's scratch database for `preset` (see `open_scratch_in`),
/// with the commit-time prune on for B+Tree presets and off for the others.
///
/// DB-78, owner decisions 110 and 111: the library default stays off; the
/// server turns it on. On the LSM the prune's range scans step over the engine
/// tombstones its deletes leave until compaction, so commit latency grows
/// with the history (`docs/plan-version-cleanup.md`, "Measured in step 4");
/// LSM presets keep it off until the scan seek (design steps 6 and 7).
pub fn open_server_database(
    preset: &'static Preset,
    sync_mode: SyncMode,
    parent: Option<&std::path::Path>,
) -> interchangedb::Result<OpenDb> {
    let database = open_scratch_in(preset, sync_mode, parent)?;
    database.set_commit_prune(preset.engine == EngineKind::BTree);
    Ok(database)
}

/// Per-connection handler set. `admitted` is false for a connection beyond the
/// cap: its startup is answered with a FATAL error.
struct Handlers {
    database: Arc<OpenDb>,
    admitted: bool,
}

impl PgWireServerHandlers for Handlers {
    fn startup_handler(&self) -> Arc<impl auth::StartupHandler> {
        Arc::new(handlers::Startup {
            database: self.database.clone(),
            admitted: self.admitted,
        })
    }

    fn simple_query_handler(&self) -> Arc<impl query::SimpleQueryHandler> {
        Arc::new(handlers::SimpleQuery)
    }

    fn extended_query_handler(&self) -> Arc<impl query::ExtendedQueryHandler> {
        Arc::new(handlers::ExtendedRefusal)
    }
}

pub struct Server {
    listener: TcpListener,
    database: Arc<OpenDb>,
    connections_max: usize,
}

impl Server {
    pub async fn bind(
        address: impl ToSocketAddrs,
        database: OpenDb,
        connections_max: usize,
    ) -> io::Result<Server> {
        assert!(
            connections_max > 0,
            "a server with no connections is useless"
        );
        Ok(Server {
            listener: TcpListener::bind(address).await?,
            database: Arc::new(database),
            connections_max,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accept connections forever. The caller stops it by dropping the
    /// future (the binary does so on SIGTERM or SIGINT).
    ///
    /// At most `connections_max` connections are served at once. A further
    /// connection is still accepted, so the client gets a readable FATAL error
    /// (SQLSTATE 53300) instead of a reset; it holds no permit and pgwire
    /// drops it after the error.
    // NOTE: refused connections are not counted. Each lives only until its
    // startup message is answered or pgwire's startup timeout fires.
    pub async fn run(self) -> Infallible {
        let permits = Arc::new(Semaphore::new(self.connections_max));
        // An event loop: it never ends, by design.
        loop {
            let (socket, _peer) = accept_until_ok(|| self.listener.accept()).await;
            let permit = permits.clone().try_acquire_owned().ok();
            let handlers = Arc::new(Handlers {
                database: self.database.clone(),
                admitted: permit.is_some(),
            });
            tokio::spawn(async move {
                // The permit lives as long as the connection.
                let _permit = permit;
                // A client that hangs up mid-message is not a server error.
                let _ = process_socket(socket, None, handlers).await;
            });
        }
    }
}

/// How long to wait after a failed `accept` before the next try.
const ACCEPT_RETRY_PAUSE: Duration = Duration::from_millis(50);

/// Call `accept` until it succeeds. An error belongs to one connection (for
/// example ECONNABORTED when a client left while queued) or to the process
/// (EMFILE/ENFILE: out of file descriptors), and neither may end the server:
/// log it and try again. The pause keeps a repeating error from spinning the
/// loop.
pub async fn accept_until_ok<T, Fut>(mut accept: impl FnMut() -> Fut) -> T
where
    Fut: Future<Output = io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                eprintln!("idb-pgserver: accept failed, retrying: {error}");
                tokio::time::sleep(ACCEPT_RETRY_PAUSE).await;
            }
        }
    }
}
