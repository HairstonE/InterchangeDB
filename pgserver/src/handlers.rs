//! The pgwire handlers: startup (trust authentication), simple query, and a
//! refusal for the extended protocol.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{stream, Sink, SinkExt};
use interchangedb::preset::{AnySession, OpenDb};
use interchangedb::session::QueryResult;
use interchangedb::Error;
use pgwire::api::auth::{
    finish_authentication, protocol_negotiation, save_startup_parameters_to_metadata,
    ServerParameterProvider, StartupHandler,
};
use pgwire::api::portal::Portal;
use pgwire::api::query::{
    send_execution_response, send_query_response, send_ready_for_query, ExtendedQueryHandler,
    SimpleQueryHandler,
};
use pgwire::api::results::{
    DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldFormat, FieldInfo,
    QueryResponse, Response, Tag,
};
use pgwire::api::stmt::{NoopQueryParser, StoredStatement};
use pgwire::api::store::PortalStore;
use pgwire::api::{
    ClientInfo, ClientPortalStore, PgWireConnectionState, PidSecretKeyGenerator,
    RandomPidSecretKeyGenerator, Type,
};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::data::{DataRow, RowDescription};
use pgwire::messages::extendedquery::Parse;
use pgwire::messages::response::{EmptyQueryResponse, TransactionStatus};
use pgwire::messages::simplequery::Query;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::types::format::FormatOptions;
use sqlparser::ast::Statement;

use crate::convert::{self, TransactionCommand};

/// The `server_version` clients see. "18.0" is what psycopg and libpq parse
/// (they read the leading numbers); the suffix names this server.
const SERVER_VERSION: &str = "18.0-interchangedb";

/// The engine session of one connection, kept in the connection's extension
/// store. The lock is taken only inside `spawn_blocking`, one query at a time.
///
/// The session is an `Option` only so `Drop` can take it. Dropping a
/// `Session` does not roll back its open transaction, so `Drop` does it: a
/// connection that ends mid-transaction (Terminate, or a client that vanishes)
/// must release its locks and writes.
struct SessionSlot(Mutex<Option<AnySession>>);

impl Drop for SessionSlot {
    fn drop(&mut self) {
        let session = self.0.get_mut().expect("session lock is never poisoned");
        let Some(session) = session.take() else {
            return;
        };
        if !session.in_transaction() {
            return;
        }
        let rollback = move || {
            let mut session = session;
            if let Err(error) = session.execute("ROLLBACK") {
                eprintln!("idb-pgserver: rollback of an abandoned transaction failed: {error}");
            }
        };
        // The rollback may block on disk, so keep it off the reactor thread
        // when there is a runtime; run it inline otherwise.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(rollback)),
            Err(_) => rollback(),
        }
    }
}

/// Run `work` on the connection's session on a blocking thread. A panic in
/// the engine aborts the process.
// NOTE: `spawn_blocking`, not a thread per connection. `execute` is
// synchronous and may block on disk, so it must stay off the reactor
// threads. `spawn_blocking` gives that with no channel code; the pool's
// 512-thread default is far above the connection cap. A panic in the engine
// (a failed assertion) means state may be corrupt; CLAUDE.md says crash, so
// end the whole process rather than let tokio swallow the panic into one dead
// connection.
async fn on_session<T: Send + 'static>(
    slot: Arc<SessionSlot>,
    work: impl FnOnce(&mut AnySession) -> T + Send + 'static,
) -> T {
    let joined = tokio::task::spawn_blocking(move || {
        let mut guard = slot.0.lock().expect("session lock is never poisoned");
        work(guard.as_mut().expect("session is present until drop"))
    })
    .await;
    match joined {
        Ok(value) => value,
        Err(_) => {
            eprintln!("idb-pgserver: engine panicked, aborting the process");
            std::process::abort();
        }
    }
}

fn user_error(severity: &str, code: &str, message: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        severity.to_owned(),
        code.to_owned(),
        message,
    )))
}

struct ParameterProvider;

impl ServerParameterProvider for ParameterProvider {
    fn server_parameters<C>(&self, client: &C) -> Option<HashMap<String, String>>
    where
        C: ClientInfo,
    {
        // Postgres sends the client's `application_name` (empty if none) and
        // the user as `session_authorization`; trust authentication accepts
        // the user as given. The server is never a standby and never read
        // only. Not sent, because the server cannot state them truthfully:
        // IntervalStyle, is_superuser, scram_iterations, search_path.
        let metadata = client.metadata();
        let from_client = |name: &str| metadata.get(name).cloned().unwrap_or_default();
        let parameters = [
            ("server_version", SERVER_VERSION.to_owned()),
            ("client_encoding", "UTF8".to_owned()),
            ("server_encoding", "UTF8".to_owned()),
            ("DateStyle", "ISO, MDY".to_owned()),
            ("TimeZone", "UTC".to_owned()),
            ("integer_datetimes", "on".to_owned()),
            ("standard_conforming_strings", "on".to_owned()),
            ("application_name", from_client("application_name")),
            ("session_authorization", from_client("user")),
            ("in_hot_standby", "off".to_owned()),
            ("default_transaction_read_only", "off".to_owned()),
        ];
        Some(
            parameters
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        )
    }
}

/// The first startup parameter that the server cannot honor, as a message.
/// Storing such a value silently would make a session that behaves unlike
/// what the client asked for (`-c default_transaction_read_only=on`). The
/// accepted ones are what psql and psycopg always send and that need no
/// behavior here. `_pq_.` options belong to protocol negotiation.
fn unhonored_startup_parameter(parameters: &BTreeMap<String, String>) -> Option<String> {
    // BTreeMap order: the first refusal is the same on every run.
    for name in parameters.keys() {
        let value = parameters[name].as_str();
        // Run-time parameter names are case-insensitive; libpq sends `timezone`
        // (from PGTZ) in lower case.
        let honored = match name.to_ascii_lowercase().as_str() {
            "user" | "database" | "application_name" | "extra_float_digits" => true,
            // The session time zone is UTC and cannot change.
            "timezone" => {
                value.eq_ignore_ascii_case("utc") || value.eq_ignore_ascii_case("etc/utc")
            }
            "client_encoding" => {
                value.eq_ignore_ascii_case("utf8") || value.eq_ignore_ascii_case("utf-8")
            }
            // Dates are always written as ISO, month first.
            "datestyle" => {
                value.eq_ignore_ascii_case("iso") || value.eq_ignore_ascii_case("iso, mdy")
            }
            "replication" => matches!(value, "false" | "off" | "0" | "no"),
            other => other.starts_with("_pq_."),
        };
        if !honored {
            return Some(format!(
                "startup parameter {name:?} = {value:?} is not supported"
            ));
        }
    }
    None
}

/// Refuse a startup the way Postgres does: a FATAL ErrorResponse and then the
/// close, with no ReadyForQuery. pgwire's own error path sends ReadyForQuery
/// after every error, even a fatal one, so the handler sends the error and
/// closes the sink itself; the `Err` it returns only stops the handshake, and
/// pgwire's attempt to send that error again fails on the closed sink.
async fn refuse_startup<C>(client: &mut C, code: &str, message: String) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let info = ErrorInfo::new("FATAL".to_owned(), code.to_owned(), message.clone());
    feed_error(client, info).await?;
    SinkExt::<PgWireBackendMessage>::close(client).await?;
    Err(user_error("FATAL", code, message))
}

/// Trust authentication: any user, password and database name is accepted. A
/// connection beyond the cap (`admitted == false`) is refused with a FATAL
/// error at startup, which pgwire turns into a closed connection.
pub struct Startup {
    pub database: Arc<OpenDb>,
    pub admitted: bool,
}

#[async_trait]
impl StartupHandler for Startup {
    async fn on_startup<C>(
        &self,
        client: &mut C,
        message: PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let PgWireFrontendMessage::Startup(startup) = message else {
            // Trust auth never asks for a password, so nothing else is valid.
            return Err(user_error(
                "FATAL",
                "08P01",
                "unexpected startup message".into(),
            ));
        };
        if !self.admitted {
            return refuse_startup(
                client,
                "53300",
                "too many connections: the server's connection limit is reached".into(),
            )
            .await;
        }
        if let Some(refusal) = unhonored_startup_parameter(&startup.parameters) {
            return refuse_startup(client, "0A000", refusal).await;
        }
        protocol_negotiation(client, &startup).await?;
        save_startup_parameters_to_metadata(client, &startup);
        let (pid, secret_key) = RandomPidSecretKeyGenerator::default().generate(client);
        client.set_pid_and_secret_key(pid, secret_key);
        client
            .session_extensions()
            .insert(SessionSlot(Mutex::new(Some(self.database.session()))));
        finish_authentication(client, &ParameterProvider).await
    }
}

/// Simple Query: one or several statements per message.
// NOTE: SET and SHOW handling is DB-39. Today they reach the engine like any
// other SQL.
pub struct SimpleQuery;

/// Where a message stands between its statements.
struct Block {
    /// Idle, in a transaction block, or in a failed one.
    status: TransactionStatus,
    /// The handler opened an engine transaction for a message that holds
    /// several statements and no transaction block is open. Postgres calls it
    /// the implicit transaction: it commits at the end of the message and
    /// rolls back on the first error. A BEGIN inside the message turns it into
    /// the explicit block.
    implicit_open: bool,
}

#[async_trait]
impl SimpleQueryHandler for SimpleQuery {
    /// Replaces pgwire's default so that the handler can send several
    /// statements' replies in order and decide the final transaction status.
    // NOTE: the default `on_query` also arms query cancel through a
    // `ConnectionHandle`; this server registers none (`process_socket` is
    // called without a connection manager), so nothing is lost.
    async fn on_query<C>(&self, client: &mut C, query: Query) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        if !matches!(client.state(), PgWireConnectionState::ReadyForQuery) {
            return Err(PgWireError::NotReadyForQuery);
        }
        client.set_state(PgWireConnectionState::QueryInProgress);
        let mut status = client.transaction_status();
        // Every slice is parsed before any runs. A syntax error is an error
        // in every state, including the failed state (Postgres answers 42601
        // there too), and nothing of the message runs. A message with no
        // statement is an empty query.
        match convert::parse_message(&query.query) {
            Err(message) => {
                let info = ErrorInfo::new("ERROR".to_owned(), "42601".to_owned(), message);
                feed_error(client, info).await?;
                status = status.to_error_state();
            }
            Ok(parsed) if parsed.is_empty() => {
                client
                    .feed(PgWireBackendMessage::EmptyQueryResponse(
                        EmptyQueryResponse::new(),
                    ))
                    .await?;
            }
            Ok(parsed) => status = run_message(client, &parsed).await?,
        }
        client.set_state(PgWireConnectionState::ReadyForQuery);
        client.set_transaction_status(status);
        send_ready_for_query(client, status).await
    }

    async fn do_query<C>(&self, _client: &mut C, _query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        unreachable!("on_query is overridden and never calls do_query")
    }
}

/// Run the statements of one message in order and return the transaction
/// status for the closing ReadyForQuery. The first error ends the message.
///
/// Postgres runs a message with several statements outside a transaction
/// block as one implicit transaction: an error in statement k undoes
/// statements 1..k-1. The engine session has no such mode, so the handler
/// wraps the message in BEGIN / COMMIT on the session and rolls back on error.
// NOTE: the engine's DDL is not transactional, so a CREATE TABLE or CREATE
// INDEX of a message that later fails stays; Postgres would undo it.
async fn run_message<C>(
    client: &mut C,
    parsed: &[(&str, Statement)],
) -> PgWireResult<TransactionStatus>
where
    C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
    C::Error: Debug,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let slot = client
        .session_extensions()
        .get::<SessionSlot>()
        .expect("startup stores the session before any query");
    let mut block = Block {
        status: client.transaction_status(),
        implicit_open: false,
    };
    if !open_implicit(client, &slot, &mut block, parsed.len()).await? {
        return Ok(block.status);
    }
    // The engine gets the client's own text of each statement, never a
    // re-rendering of the parse tree (a render can change string data).
    for (index, (sql, statement)) in parsed.iter().enumerate() {
        let following = parsed.len() - index - 1;
        if !run_statement(client, &slot, &mut block, sql, statement, following).await? {
            return Ok(block.status);
        }
    }
    if block.implicit_open {
        let committed = on_session(slot.clone(), |session| session.execute("COMMIT")).await;
        block.implicit_open = false;
        if let Err(error) = committed {
            fail(client, &slot, &mut block, &error).await?;
        }
    }
    Ok(block.status)
}

/// Open the implicit transaction when no block is open and at least two
/// statements are left to run (one statement is atomic on its own). Returns
/// false when the engine refused to begin: the error is sent and the message ends.
async fn open_implicit<C>(
    client: &mut C,
    slot: &Arc<SessionSlot>,
    block: &mut Block,
    statements_left: usize,
) -> PgWireResult<bool>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    assert!(!block.implicit_open, "no implicit transaction is open yet");
    if block.status != TransactionStatus::Idle || statements_left < 2 {
        return Ok(true);
    }
    match on_session(slot.clone(), |session| session.execute("BEGIN")).await {
        Ok(_) => {
            block.implicit_open = true;
            Ok(true)
        }
        Err(error) => {
            feed_error(client, error_info(&error)).await?;
            Ok(false)
        }
    }
}

/// Run one statement and send its reply. `following` is the number of
/// statements after it in the message. Returns false when the message must
/// stop: the statement failed.
async fn run_statement<C>(
    client: &mut C,
    slot: &Arc<SessionSlot>,
    block: &mut Block,
    sql: &str,
    statement: &Statement,
    following: usize,
) -> PgWireResult<bool>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    C::Error: Debug,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let command = convert::transaction_command(statement);
    // Postgres's failed-transaction rule: only ROLLBACK and COMMIT are
    // accepted, and COMMIT acts as ROLLBACK. A COMMIT or ROLLBACK with AND
    // CHAIN is not plain: the engine refuses it and the state stays failed.
    if block.status == TransactionStatus::Error {
        let chained = matches!(
            statement,
            Statement::Commit { .. } | Statement::Rollback { .. }
        );
        if command == Some(TransactionCommand::End) {
            let ended = on_session(slot.clone(), |session| {
                if session.in_transaction() {
                    session.execute("ROLLBACK").map(|_| ())
                } else {
                    Ok(())
                }
            })
            .await;
            if let Err(error) = ended {
                feed_error(client, error_info(&error)).await?;
                return Ok(false);
            }
            block.status = TransactionStatus::Idle;
            send_tag(client, Tag::new("ROLLBACK")).await?;
            // The rest of the message is a new implicit transaction.
            return open_implicit(client, slot, block, following).await;
        }
        if !chained {
            let info = ErrorInfo::new(
                "ERROR".to_owned(),
                "25P02".to_owned(),
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            );
            feed_error(client, info).await?;
            return Ok(false);
        }
    }
    // Postgres warns and keeps the state when a plain transaction command
    // does not fit it: BEGIN inside a block (25001), COMMIT or ROLLBACK
    // outside one (25P01; the implicit transaction of a message is not a
    // block). The engine would raise an error and fail the open transaction.
    // Inside the implicit transaction of a message, COMMIT or ROLLBACK still
    // ends the engine transaction (Postgres 18: `insert; rollback` leaves no
    // row), and the rest of the message begins a new one.
    let misplaced = match (block.status, command) {
        (TransactionStatus::Transaction, Some(TransactionCommand::Begin)) => {
            Some(("25001", "there is already a transaction in progress"))
        }
        (TransactionStatus::Idle, Some(TransactionCommand::End)) => {
            Some(("25P01", "there is no transaction in progress"))
        }
        _ => None,
    };
    if let Some((code, message)) = misplaced {
        let notice = ErrorInfo::new("WARNING".to_owned(), code.to_owned(), message.to_owned());
        client
            .feed(PgWireBackendMessage::NoticeResponse(notice.into()))
            .await?;
        if block.implicit_open && command == Some(TransactionCommand::End) {
            let ended = on_session(slot.clone(), {
                let sql = sql.to_owned();
                move |session| session.execute(&sql)
            })
            .await;
            block.implicit_open = false;
            if let Err(error) = ended {
                fail(client, slot, block, &error).await?;
                return Ok(false);
            }
        }
        send_tag(client, Tag::new(convert::command_name(statement))).await?;
        if block.status == TransactionStatus::Idle && command == Some(TransactionCommand::End) {
            return open_implicit(client, slot, block, following).await;
        }
        return Ok(true);
    }
    // A BEGIN inside a message that the handler already wrapped: the engine
    // transaction is open, so it only becomes the explicit block.
    if block.implicit_open && command == Some(TransactionCommand::Begin) {
        block.implicit_open = false;
        block.status = TransactionStatus::Transaction;
        send_tag(client, Tag::new(convert::command_name(statement))).await?;
        return Ok(true);
    }
    let sql = sql.to_owned();
    match on_session(slot.clone(), move |session| session.execute(&sql)).await {
        Ok(result) => {
            send_result(client, statement, result).await?;
            match command {
                Some(TransactionCommand::Begin) => block.status = TransactionStatus::Transaction,
                Some(TransactionCommand::End) => {
                    block.status = TransactionStatus::Idle;
                    return open_implicit(client, slot, block, following).await;
                }
                None => {}
            }
            Ok(true)
        }
        Err(error) => {
            fail(client, slot, block, &error).await?;
            Ok(false)
        }
    }
}

/// Send the error and move the state as Postgres does: an error undoes the
/// message's implicit transaction (status stays idle); inside a block it
/// fails the block; in a failed block it stays failed.
async fn fail<C>(
    client: &mut C,
    slot: &Arc<SessionSlot>,
    block: &mut Block,
    error: &Error,
) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    feed_error(client, error_info(error)).await?;
    if block.implicit_open {
        block.implicit_open = false;
        let rolled_back = on_session(slot.clone(), |session| {
            if session.in_transaction() {
                session.execute("ROLLBACK").map(|_| ())
            } else {
                Ok(())
            }
        })
        .await;
        // NOTE (Q-110): the engine's ROLLBACK leaves entries in a unique
        // secondary index for the rows it undoes; this is the engine's defect.
        if let Err(error) = rolled_back {
            // The engine could not undo the message: its state is unknown.
            eprintln!("idb-pgserver: rollback of a failed message failed: {error}");
        }
    } else if block.status == TransactionStatus::Transaction {
        block.status = TransactionStatus::Error;
    }
    Ok(())
}

async fn send_tag<C>(client: &mut C, tag: Tag) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    C::Error: Debug,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    send_execution_response(client, tag).await
}

async fn feed_error<C>(client: &mut C, info: ErrorInfo) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    client
        .feed(PgWireBackendMessage::ErrorResponse(info.into()))
        .await?;
    Ok(())
}

/// Send an EXPLAIN result by hand: pgwire's query response always appends a
/// row count to the tag, and Postgres's EXPLAIN tag is the bare `EXPLAIN`.
async fn feed_explain<C>(client: &mut C, plan: &str) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let fields = vec![FieldInfo::new(
        "QUERY PLAN".to_owned(),
        None,
        None,
        Type::TEXT,
        FieldFormat::Text,
    )
    .with_type_size(-1)];
    let texts = plan
        .lines()
        .map(|line| vec![Some(line.to_owned())])
        .collect();
    let (fields, data_rows) = encode_rows(fields, texts)?;
    client
        .feed(PgWireBackendMessage::RowDescription(RowDescription::new(
            fields.iter().map(Into::into).collect(),
        )))
        .await?;
    for row in data_rows {
        client.feed(PgWireBackendMessage::DataRow(row)).await?;
    }
    client
        .feed(PgWireBackendMessage::CommandComplete(
            Tag::new("EXPLAIN").into(),
        ))
        .await?;
    Ok(())
}

fn error_info(error: &Error) -> ErrorInfo {
    ErrorInfo::new(
        "ERROR".to_owned(),
        convert::sqlstate(error).to_owned(),
        error.to_string(),
    )
}

/// Send the reply for an engine result. The tag comes from the parsed
/// statement kind (`convert::command_name`), never from the SQL text.
async fn send_result<C>(
    client: &mut C,
    statement: &Statement,
    result: QueryResult,
) -> PgWireResult<()>
where
    C: Sink<PgWireBackendMessage> + Unpin,
    C::Error: Debug,
    PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
{
    let name = convert::command_name(statement);
    match result {
        QueryResult::Rows { schema, rows } => {
            let fields = schema
                .columns
                .iter()
                .map(|column| {
                    FieldInfo::new(
                        column.name.clone(),
                        None,
                        None,
                        convert::wire_type(&column.ty),
                        FieldFormat::Text,
                    )
                    .with_type_size(convert::type_size(&column.ty))
                    .with_type_modifier(convert::type_modifier(&column.ty))
                })
                .collect();
            let texts = rows
                .iter()
                .map(|row| {
                    assert_eq!(
                        row.len(),
                        schema.columns.len(),
                        "a row has one value per column"
                    );
                    row.iter()
                        .zip(&schema.columns)
                        .map(|(value, column)| convert::value_text(value, &column.ty))
                        .collect()
                })
                .collect();
            let (fields, data_rows) = encode_rows(fields, texts)?;
            let mut response =
                QueryResponse::new(fields, stream::iter(data_rows.into_iter().map(Ok)));
            response.command_tag = name.to_owned();
            send_query_response(client, response, true).await
        }
        QueryResult::Explain(plan) => feed_explain(client, &plan).await,
        QueryResult::Affected(count) => {
            let count = usize::try_from(count).expect("row count fits in usize");
            send_tag(
                client,
                match statement {
                    // `name` is INSERT also for `WITH ... INSERT` (a query).
                    _ if name == "INSERT" => Tag::new(name).with_oid(0).with_rows(count),
                    // TRUNCATE runs as a DELETE here, but Postgres sends no count.
                    Statement::Truncate { .. } => Tag::new(name),
                    _ => Tag::new(name).with_rows(count),
                },
            )
            .await
        }
        QueryResult::Ack => send_tag(client, Tag::new(name)).await,
    }
}

/// Render rows to text-format `DataRow`s under `fields`.
fn encode_rows(
    fields: Vec<FieldInfo>,
    texts: Vec<Vec<Option<String>>>,
) -> PgWireResult<(Arc<Vec<FieldInfo>>, Vec<DataRow>)> {
    let fields = Arc::new(fields);
    let options = FormatOptions::default();
    let mut encoder = DataRowEncoder::new(fields.clone());
    let mut data_rows = Vec::with_capacity(texts.len());
    for row in &texts {
        assert_eq!(row.len(), fields.len(), "row width matches the schema");
        for text in row {
            // The text is already rendered, so encode it as VARCHAR text; the
            // RowDescription carries the real column type.
            encoder.encode_field_with_type_and_format(
                text,
                &Type::VARCHAR,
                FieldFormat::Text,
                &options,
            )?;
        }
        data_rows.push(encoder.take_row());
    }
    Ok((fields, data_rows))
}

/// The extended protocol (Parse/Bind/Execute) is not built yet; Parse fails
/// cleanly so the client sees `0A000` and the connection stays usable.
// NOTE: DB-37 replaces this with a real handler.
pub struct ExtendedRefusal;

#[async_trait]
impl ExtendedQueryHandler for ExtendedRefusal {
    type Statement = String;
    type QueryParser = NoopQueryParser;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        Arc::new(NoopQueryParser)
    }

    async fn on_parse<C>(&self, _client: &mut C, _message: Parse) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        Err(user_error(
            "ERROR",
            "0A000",
            "the extended query protocol is not supported yet; use the simple protocol".into(),
        ))
    }

    async fn do_query<C>(
        &self,
        _client: &mut C,
        _portal: &Portal<Self::Statement>,
        _max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        unreachable!("Parse is refused, so no portal exists")
    }

    async fn do_describe_statement<C>(
        &self,
        _client: &mut C,
        _statement: &StoredStatement<Self::Statement>,
    ) -> PgWireResult<DescribeStatementResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        unreachable!("Parse is refused, so no statement exists")
    }

    async fn do_describe_portal<C>(
        &self,
        _client: &mut C,
        _portal: &Portal<Self::Statement>,
    ) -> PgWireResult<DescribePortalResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        unreachable!("Parse is refused, so no portal exists")
    }
}
