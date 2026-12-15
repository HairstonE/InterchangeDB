//! The pgwire handlers: startup (trust authentication), simple query, and a
//! refusal for the extended protocol.

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{stream, Sink, SinkExt};
use interchangedb::preset::{AnySession, OpenDb};
use interchangedb::session::QueryResult;
use interchangedb::sql::frontend::parse;
use interchangedb::Error;
use pgwire::api::auth::{
    finish_authentication, protocol_negotiation, save_startup_parameters_to_metadata,
    ServerParameterProvider, StartupHandler,
};
use pgwire::api::portal::Portal;
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{
    DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldFormat, FieldInfo,
    QueryResponse, Response, Tag,
};
use pgwire::api::stmt::{NoopQueryParser, StoredStatement};
use pgwire::api::store::PortalStore;
use pgwire::api::{
    ClientInfo, ClientPortalStore, PidSecretKeyGenerator, RandomPidSecretKeyGenerator, Type,
};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::data::{DataRow, RowDescription};
use pgwire::messages::extendedquery::Parse;
use pgwire::messages::response::TransactionStatus;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::types::format::FormatOptions;
use sqlparser::ast::Statement;

use crate::convert;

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
    fn server_parameters<C>(&self, _client: &C) -> Option<HashMap<String, String>>
    where
        C: ClientInfo,
    {
        let parameters = [
            ("server_version", SERVER_VERSION),
            ("client_encoding", "UTF8"),
            ("server_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("TimeZone", "UTC"),
            ("integer_datetimes", "on"),
            ("standard_conforming_strings", "on"),
        ];
        Some(
            parameters
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        )
    }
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
            return Err(user_error(
                "FATAL",
                "53300",
                "too many connections: the server's connection limit is reached".into(),
            ));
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

/// Simple Query, one statement per message.
// NOTE: several statements in one message (`a; b`) are DB-36. SET and SHOW
// handling is DB-39. Today they reach the engine like any other SQL.
pub struct SimpleQuery;

#[async_trait]
impl SimpleQueryHandler for SimpleQuery {
    async fn do_query<C>(&self, client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let slot = client
            .session_extensions()
            .get::<SessionSlot>()
            .expect("startup stores the session before any query");
        // The parser that the engine uses: it decides statement count, kind
        // and tag. A syntax error is an error in every state, including the
        // failed-transaction state (Postgres answers 42601 there too); only a
        // message with no statement is an empty query.
        let statements = match parse(query) {
            Ok(statements) => statements,
            Err(error) => return Ok(vec![Response::Error(Box::new(error_info(&error)))]),
        };
        // NOTE: several statements in one message are refused as a whole
        // (DB-36 builds them). This check comes first, so nothing runs and the
        // transaction state stays as it was, in every state. The error is fed
        // here and not returned as a `Response::Error`, which pgwire would turn
        // into the failed-transaction state.
        if statements.len() > 1 {
            feed_error(
                client,
                ErrorInfo::new(
                    "ERROR".to_owned(),
                    "0A000".to_owned(),
                    "several statements in one message are not supported yet".to_owned(),
                ),
            )
            .await?;
            return Ok(vec![]);
        }
        let statement = statements.first();
        // Postgres's failed-transaction rule: after an error inside a
        // transaction block (status 'E'), only ROLLBACK and COMMIT are
        // accepted, and COMMIT acts as ROLLBACK. An empty query is still empty.
        if client.transaction_status() == TransactionStatus::Error {
            return match statement {
                None => Ok(vec![Response::EmptyQuery]),
                Some(Statement::Rollback { .. } | Statement::Commit { .. }) => {
                    on_session(slot, |session| {
                        if session.in_transaction() {
                            session.execute("ROLLBACK").map(|_| ())
                        } else {
                            Ok(())
                        }
                    })
                    .await
                    .map_err(|error| error_response(&error))?;
                    Ok(vec![Response::TransactionEnd(Tag::new("ROLLBACK"))])
                }
                Some(_) => Ok(vec![Response::Error(Box::new(ErrorInfo::new(
                    "ERROR".to_owned(),
                    "25P02".to_owned(),
                    "current transaction is aborted, commands ignored until end of transaction \
                     block"
                        .to_owned(),
                )))]),
            };
        }
        // Postgres warns and keeps the state when a transaction command does
        // not fit it: BEGIN inside a transaction (25001), COMMIT or ROLLBACK
        // outside one (25P01). The engine would raise an error instead, which
        // would wrongly fail the open transaction. The handler's own state is
        // the truth here: the failed state was handled above.
        let in_transaction = client.transaction_status() == TransactionStatus::Transaction;
        let misplaced = match statement {
            Some(Statement::StartTransaction { .. }) if in_transaction => {
                Some(("25001", "there is already a transaction in progress"))
            }
            Some(Statement::Commit { .. } | Statement::Rollback { .. }) if !in_transaction => {
                Some(("25P01", "there is no transaction in progress"))
            }
            _ => None,
        };
        if let (Some((code, message)), Some(statement)) = (misplaced, statement) {
            let notice = ErrorInfo::new("WARNING".to_owned(), code.to_owned(), message.to_owned());
            client
                .feed(PgWireBackendMessage::NoticeResponse(notice.into()))
                .await?;
            client
                .feed(PgWireBackendMessage::CommandComplete(
                    Tag::new(convert::command_name(statement)).into(),
                ))
                .await?;
            return Ok(vec![]);
        }
        let sql = query.to_owned();
        let (result, was_in_transaction, is_in_transaction) = on_session(slot, move |session| {
            let was_in_transaction = session.in_transaction();
            let result = session.execute(&sql);
            (result, was_in_transaction, session.in_transaction())
        })
        .await;
        let response = match result {
            Ok(QueryResult::Explain(plan)) => {
                feed_explain(client, &plan).await?;
                return Ok(vec![]);
            }
            Ok(result) => response_of(statement, result, was_in_transaction, is_in_transaction)?,
            Err(error) => Response::Error(Box::new(error_info(&error))),
        };
        Ok(vec![response])
    }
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

fn error_response(error: &Error) -> PgWireError {
    PgWireError::UserError(Box::new(error_info(error)))
}

/// Map an engine result to a response. The tag comes from the parsed
/// statement kind (`convert::command_name`), never from the SQL text.
fn response_of(
    statement: Option<&Statement>,
    result: QueryResult,
    was_in_transaction: bool,
    is_in_transaction: bool,
) -> PgWireResult<Response> {
    // A statement that parses to nothing (only a comment) is an empty query.
    let Some(statement) = statement else {
        return Ok(Response::EmptyQuery);
    };
    let name = convert::command_name(statement);
    Ok(match result {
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
                })
                .collect();
            let texts = rows
                .iter()
                .map(|row| row.iter().map(convert::value_text).collect())
                .collect();
            let (fields, data_rows) = encode_rows(fields, texts)?;
            let mut response =
                QueryResponse::new(fields, stream::iter(data_rows.into_iter().map(Ok)));
            response.command_tag = name.to_owned();
            Response::Query(response)
        }
        QueryResult::Explain(_) => unreachable!("EXPLAIN is sent by feed_explain"),
        QueryResult::Affected(count) => {
            let count = usize::try_from(count).expect("row count fits in usize");
            Response::Execution(match statement {
                Statement::Insert(_) => Tag::new(name).with_oid(0).with_rows(count),
                _ => Tag::new(name).with_rows(count),
            })
        }
        QueryResult::Ack => {
            let tag = Tag::new(name);
            match (was_in_transaction, is_in_transaction) {
                (false, true) => Response::TransactionStart(tag),
                (true, false) => Response::TransactionEnd(tag),
                _ => Response::Execution(tag),
            }
        }
    })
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
