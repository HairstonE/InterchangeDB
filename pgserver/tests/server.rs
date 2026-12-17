//! Integration tests: start the server in-process on an ephemeral port and
//! talk to it with a real client (`tokio-postgres`). Only the simple query
//! protocol is built, so every statement goes through `simple_query`.

use std::net::SocketAddr;

use idb_pgserver::Server;
use interchangedb::preset::{open_scratch, Preset};
use interchangedb::wal::SyncMode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage, SimpleQueryRow};

async fn start(connections_max: usize) -> SocketAddr {
    let preset = Preset::by_name("default").expect("default preset exists");
    let database = open_scratch(preset, SyncMode::NoSync).expect("open scratch");
    let server = Server::bind("127.0.0.1:0", database, connections_max)
        .await
        .expect("bind");
    let address = server.local_addr().expect("address");
    tokio::spawn(server.run());
    address
}

async fn connect(address: SocketAddr) -> Result<Client, tokio_postgres::Error> {
    // Trust auth: user, password and database are arbitrary on purpose.
    let config = format!(
        "host=127.0.0.1 port={} user=anyone password=anything dbname=whatever",
        address.port()
    );
    let (client, connection) = tokio_postgres::connect(&config, NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

fn rows(messages: Vec<SimpleQueryMessage>) -> Vec<SimpleQueryRow> {
    messages
        .into_iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(row),
            _ => None,
        })
        .collect()
}

fn completed(messages: &[SimpleQueryMessage]) -> Option<u64> {
    messages.iter().find_map(|message| match message {
        SimpleQueryMessage::CommandComplete(count) => Some(*count),
        _ => None,
    })
}

/// Covers: startup with trust auth, and a clean disconnect (the server stays up).
#[tokio::test]
async fn connect_and_disconnect() {
    let address = start(8).await;
    let client = connect(address).await.expect("connect");
    drop(client);
    connect(address).await.expect("server still accepts");
}

/// Covers: `SELECT 1` with no FROM returns one row with value 1. (The type
/// OID is not visible to a simple-protocol client; the psycopg check reports it.)
#[tokio::test]
async fn select_one() {
    let client = connect(start(8).await).await.expect("connect");
    let result = rows(client.simple_query("SELECT 1").await.expect("select"));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].get(0), Some("1"));
}

/// Covers: CREATE TABLE and INSERT tags, SELECT of several rows in text
/// format, booleans as t/f, and NULL arriving as SQL NULL.
#[tokio::test]
async fn create_insert_select_with_null() {
    let client = connect(start(8).await).await.expect("connect");
    let created = client
        .simple_query("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(20), ok BOOLEAN)")
        .await
        .expect("create");
    assert!(completed(&created).is_some());
    let inserted = client
        .simple_query("INSERT INTO t VALUES (1, 'a', true), (2, NULL, false), (3, 'c', true)")
        .await
        .expect("insert");
    assert_eq!(completed(&inserted), Some(3));
    let result = rows(
        client
            .simple_query("SELECT id, name, ok FROM t ORDER BY id")
            .await
            .expect("select"),
    );
    let seen: Vec<_> = result
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        seen,
        vec![
            (Some("1"), Some("a"), Some("t")),
            (Some("2"), None, Some("f")),
            (Some("3"), Some("c"), Some("t")),
        ]
    );
    let updated = client
        .simple_query("UPDATE t SET name = 'z' WHERE id = 1")
        .await
        .expect("update");
    assert_eq!(completed(&updated), Some(1));
    let deleted = client
        .simple_query("DELETE FROM t WHERE id >= 2")
        .await
        .expect("delete");
    assert_eq!(completed(&deleted), Some(2));
}

/// Covers: each column type reaches a real client in Postgres 18's text form
/// (DB-46 item 2: psycopg could not read a raw-microsecond timestamp). The
/// expected texts are psql output for the same TEMP table: the timestamp
/// fraction is trimmed, `char(n)` is space padded, NUMERIC keeps its scale,
/// FLOAT8 is shortest-exact. The table has no PRIMARY KEY, so `SELECT *`
/// also shows that the hidden row key is never sent.
#[tokio::test]
async fn type_text_output_matches_postgres() {
    let client = connect(start(8).await).await.expect("connect");
    client
        .simple_query(
            "CREATE TABLE tt (id INT, ts TIMESTAMP, d DATE, b BOOLEAN, n NUMERIC(6,2), \
             f FLOAT8, c CHAR(3), t CHAR)",
        )
        .await
        .expect("create");
    client
        .simple_query(
            "INSERT INTO tt VALUES \
             (1, '2026-12-16 04:31:55.123456', '2026-12-16', true, 1.50, 0.1, 'a', ' '), \
             (2, '2026-12-16 04:31:55.12', '1999-01-02', false, -2.00, 1e20, 'abc', 'x'), \
             (3, '1969-12-31 23:59:59', NULL, NULL, NULL, NULL, NULL, NULL)",
        )
        .await
        .expect("insert");
    let messages = client
        .simple_query("SELECT * FROM tt ORDER BY id")
        .await
        .expect("select");
    let result = rows(messages);
    let names: Vec<&str> = result[0].columns().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["id", "ts", "d", "b", "n", "f", "c", "t"]);
    let seen: Vec<Vec<Option<&str>>> = result
        .iter()
        .map(|row| (0..row.len()).map(|i| row.get(i)).collect())
        .collect();
    let some = |texts: [&'static str; 8]| texts.map(Some).to_vec();
    let mut last = vec![Some("3"), Some("1969-12-31 23:59:59")];
    last.extend([None; 6]);
    assert_eq!(
        seen,
        vec![
            some([
                "1",
                "2026-12-16 04:31:55.123456",
                "2026-12-16",
                "t",
                "1.50",
                "0.1",
                "a  ",
                " "
            ]),
            some([
                "2",
                "2026-12-16 04:31:55.12",
                "1999-01-02",
                "f",
                "-2.00",
                "1e+20",
                "abc",
                "x"
            ]),
            last,
        ]
    );
}

/// Covers: an engine error becomes an ErrorResponse with a SQLSTATE, and the
/// connection stays usable. Also a parse error gets 42601.
#[tokio::test]
async fn error_keeps_connection_usable() {
    let client = connect(start(8).await).await.expect("connect");
    let error = client
        .simple_query("SELECT * FROM missing_table")
        .await
        .expect_err("table does not exist");
    let state = error.code().expect("a SQLSTATE").code().to_owned();
    // Postgres 18 answers 42P01 for a missing table (psycopg, `select * from nosuch`).
    assert_eq!(state, "42P01");
    let error = client
        .simple_query("SELEC nonsense")
        .await
        .expect_err("syntax error");
    assert_eq!(error.code().expect("a SQLSTATE").code(), "42601");
    let result = rows(client.simple_query("SELECT 1").await.expect("still usable"));
    assert_eq!(result.len(), 1);
}

/// Covers: BEGIN / INSERT / ROLLBACK leaves no row, BEGIN / INSERT / COMMIT
/// keeps it.
#[tokio::test]
async fn rollback_and_commit() {
    let client = connect(start(8).await).await.expect("connect");
    client
        .simple_query("CREATE TABLE r (id INT PRIMARY KEY)")
        .await
        .expect("create");
    for statement in ["BEGIN", "INSERT INTO r VALUES (1)", "ROLLBACK"] {
        client.simple_query(statement).await.expect(statement);
    }
    let none = rows(
        client
            .simple_query("SELECT id FROM r")
            .await
            .expect("select"),
    );
    assert!(none.is_empty(), "rolled-back row must not be visible");
    for statement in ["BEGIN", "INSERT INTO r VALUES (2)", "COMMIT"] {
        client.simple_query(statement).await.expect(statement);
    }
    let one = rows(
        client
            .simple_query("SELECT id FROM r")
            .await
            .expect("select"),
    );
    assert_eq!(one.len(), 1);
}

/// Covers: two connections at once share one database; a committed row of one
/// is visible to the other.
#[tokio::test]
async fn two_connections_see_committed_rows() {
    let address = start(8).await;
    let first = connect(address).await.expect("first");
    let second = connect(address).await.expect("second");
    first
        .simple_query("CREATE TABLE s (id INT PRIMARY KEY)")
        .await
        .expect("create");
    first
        .simple_query("INSERT INTO s VALUES (7)")
        .await
        .expect("insert");
    let seen = rows(
        second
            .simple_query("SELECT id FROM s")
            .await
            .expect("select"),
    );
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].get(0), Some("7"));
}

/// Covers: the connection cap. With a cap of 2, the third connection is
/// refused with an error (SQLSTATE 53300), the first two keep working, and a
/// slot freed by a disconnect is usable again.
#[tokio::test]
async fn connection_cap_refuses_and_server_keeps_serving() {
    let address = start(2).await;
    let first = connect(address).await.expect("first");
    let second = connect(address).await.expect("second");
    let refused = connect(address).await.expect_err("third is refused");
    assert_eq!(refused.code().expect("a SQLSTATE").code(), "53300");
    first.simple_query("SELECT 1").await.expect("first works");
    second.simple_query("SELECT 1").await.expect("second works");
    drop(first);
    // The permit is released when the server notices the close; retry briefly.
    let mut reconnected = None;
    for _ in 0..50 {
        if let Ok(client) = connect(address).await {
            reconnected = Some(client);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    reconnected.expect("a freed slot is reusable");
}

/// Covers: the extended protocol is refused cleanly (0A000) and the
/// connection stays usable. `query` uses Parse/Bind/Execute.
#[tokio::test]
async fn extended_protocol_is_refused_cleanly() {
    let client = connect(start(8).await).await.expect("connect");
    let error = client.query("SELECT 1", &[]).await.expect_err("refused");
    assert_eq!(error.code().expect("a SQLSTATE").code(), "0A000");
    client.simple_query("SELECT 1").await.expect("still usable");
}

// ---- Raw protocol helpers: message-level checks that no client library shows.

/// One backend message: its type byte and body.
type Message = (u8, Vec<u8>);

async fn read_message(stream: &mut TcpStream) -> Message {
    let kind = stream.read_u8().await.expect("message type");
    let length = stream.read_i32().await.expect("message length");
    let mut body = vec![0u8; usize::try_from(length - 4).expect("length covers itself")];
    stream.read_exact(&mut body).await.expect("message body");
    (kind, body)
}

/// Read messages up to and including ReadyForQuery ('Z').
async fn read_until_ready(stream: &mut TcpStream) -> Vec<Message> {
    let mut messages = Vec::new();
    loop {
        let message = read_message(stream).await;
        let done = message.0 == b'Z';
        messages.push(message);
        if done {
            return messages;
        }
    }
}

/// Send a v3 StartupMessage and return everything up to the first ReadyForQuery.
async fn raw_startup(stream: &mut TcpStream) -> Vec<Message> {
    raw_startup_with(stream, "user\0postgres\0database\0postgres\0\0").await
}

/// Startup with the given NUL-separated parameter block (ending in `\0\0`).
/// Reads up to ReadyForQuery, or up to the ErrorResponse that ends a refused startup.
async fn raw_startup_with(stream: &mut TcpStream, parameters: &str) -> Vec<Message> {
    let parameters = parameters.as_bytes();
    let mut packet = Vec::new();
    packet.extend(((parameters.len() + 8) as i32).to_be_bytes());
    packet.extend(196_608i32.to_be_bytes());
    packet.extend(parameters);
    stream.write_all(&packet).await.expect("startup");
    let mut messages = Vec::new();
    loop {
        let message = read_message(stream).await;
        let done = message.0 == b'Z' || message.0 == b'E';
        messages.push(message);
        if done {
            return messages;
        }
    }
}

async fn raw_connect(address: SocketAddr) -> (TcpStream, Vec<Message>) {
    let mut stream = TcpStream::connect(address).await.expect("tcp");
    let messages = raw_startup(&mut stream).await;
    (stream, messages)
}

/// Send one simple Query and return the reply up to ReadyForQuery.
async fn raw_query(stream: &mut TcpStream, sql: &str) -> Vec<Message> {
    let mut packet = vec![b'Q'];
    packet.extend(((sql.len() + 5) as i32).to_be_bytes());
    packet.extend(sql.as_bytes());
    packet.push(0);
    stream.write_all(&packet).await.expect("query");
    read_until_ready(stream).await
}

fn cstring_at(body: &[u8], start: usize) -> (String, usize) {
    let end = start
        + body[start..]
            .iter()
            .position(|byte| *byte == 0)
            .expect("terminator");
    (
        String::from_utf8_lossy(&body[start..end]).into_owned(),
        end + 1,
    )
}

/// The CommandComplete tags of a reply.
fn tags(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|(kind, _)| *kind == b'C')
        .map(|(_, body)| cstring_at(body, 0).0)
        .collect()
}

/// The SQLSTATE of the ErrorResponse in a reply, if any.
fn error_code(messages: &[Message]) -> Option<String> {
    let (_, body) = messages.iter().find(|(kind, _)| *kind == b'E')?;
    let mut at = 0;
    while body[at] != 0 {
        let field = body[at];
        let (value, next) = cstring_at(body, at + 1);
        if field == b'C' {
            return Some(value);
        }
        at = next;
    }
    None
}

/// The transaction status byte of the closing ReadyForQuery.
fn status(messages: &[Message]) -> u8 {
    let (kind, body) = messages.last().expect("a reply");
    assert_eq!(*kind, b'Z');
    body[0]
}

/// Covers: the ParameterStatus values sent at startup (the seven fixed ones,
/// the empty application_name, the user as session_authorization, and
/// in_hot_standby and default_transaction_read_only off, as Postgres 18 sends
/// them; psycopg `conn.info.parameter_status`), plus
/// AuthenticationOk, BackendKeyData and an idle ReadyForQuery.
#[tokio::test]
async fn startup_parameter_status_values() {
    let (_stream, messages) = raw_connect(start(8).await).await;
    let mut parameters = std::collections::HashMap::new();
    for (kind, body) in &messages {
        if *kind == b'S' {
            let (name, next) = cstring_at(body, 0);
            parameters.insert(name, cstring_at(body, next).0);
        }
    }
    let expected = [
        ("server_version", "18.0-interchangedb"),
        ("client_encoding", "UTF8"),
        ("server_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("application_name", ""),
        ("session_authorization", "postgres"),
        ("in_hot_standby", "off"),
        ("default_transaction_read_only", "off"),
    ];
    for (name, value) in expected {
        assert_eq!(
            parameters.get(name).map(String::as_str),
            Some(value),
            "{name}"
        );
    }
    assert_eq!(parameters.len(), expected.len(), "no other parameters");
    let kinds: Vec<u8> = messages.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds.first(), Some(&b'R'), "AuthenticationOk first");
    assert!(kinds.contains(&b'K'), "BackendKeyData");
    assert_eq!(status(&messages), b'I');
}

/// Covers: an SSLRequest is refused with 'N' so the client continues in clear text.
#[tokio::test]
async fn ssl_request_is_refused() {
    let mut stream = TcpStream::connect(start(8).await).await.expect("tcp");
    stream
        .write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
        .await
        .expect("ssl request");
    assert_eq!(stream.read_u8().await.expect("answer"), b'N');
}

/// Covers: an empty query string, and a statement that is only a comment, get
/// EmptyQueryResponse ('I') and no CommandComplete.
#[tokio::test]
async fn empty_query_sends_empty_query_response() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    for sql in ["", "-- only a comment"] {
        let messages = raw_query(&mut stream, sql).await;
        let kinds: Vec<u8> = messages.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, vec![b'I', b'Z'], "{sql:?}");
    }
}

/// Covers: the command tag comes from the parsed statement kind, not the
/// words of the text: leading block comment, `--` comment, whitespace, lower
/// case, and every statement kind the engine accepts. The expected tags were
/// checked against Postgres 18 (psql and psycopg `statusmessage`; the engine only accepts the `ANALYZE TABLE t` spelling): a unique index is
/// `CREATE INDEX`, EXPLAIN is bare, `START TRANSACTION` and `BEGIN` differ.
#[tokio::test]
async fn command_tags_by_statement_kind() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let cases = [
        ("create table t (id int primary key, n int)", "CREATE TABLE"),
        ("/* seed */ INSERT INTO t VALUES (1, 0)", "INSERT 0 1"),
        ("-- line comment\nINSERT INTO t VALUES (2, 0)", "INSERT 0 1"),
        ("   \n\t insert into t values (3, 0)", "INSERT 0 1"),
        ("/* c */ update t set n = 9 where id = 3", "UPDATE 1"),
        ("-- c\n  delete from t where id = 3", "DELETE 1"),
        ("/* c */ select id from t", "SELECT 2"),
        ("insert into t select id + 10, n from t", "INSERT 0 2"),
        // `WITH ... INSERT` parses as a query around the INSERT (DB-45).
        (
            "with w as (select 20 as id) insert into t select id, 0 from w",
            "INSERT 0 1",
        ),
        // UPDATE ... FROM, DELETE ... USING and `WITH ... UPDATE` (DB-30).
        (
            "update t set n = 5 from t t2 where t.id = t2.id + 1",
            "UPDATE 2",
        ),
        (
            "with w as (select 20 as id) update t set n = 6 from w where t.id = w.id",
            "UPDATE 1",
        ),
        (
            "delete from t using t t2 where t.id = t2.id + 10",
            "DELETE 2",
        ),
        (
            "/* c */ CREATE TABLE u (id INT PRIMARY KEY, n INT)",
            "CREATE TABLE",
        ),
        ("CREATE UNIQUE INDEX ui ON u (n)", "CREATE INDEX"),
        ("-- c\n create index uj on u (id)", "CREATE INDEX"),
        ("/* c */ explain select id from t", "EXPLAIN"),
        ("analyze table t", "ANALYZE"),
        ("-- c\n begin", "BEGIN"),
        ("/* c */ rollback", "ROLLBACK"),
        ("begin transaction", "BEGIN"),
        ("commit", "COMMIT"),
        ("start transaction", "START TRANSACTION"),
        ("rollback", "ROLLBACK"),
    ];
    for (sql, tag) in cases {
        let messages = raw_query(&mut stream, sql).await;
        assert_eq!(error_code(&messages), None, "{sql:?}");
        assert_eq!(tags(&messages), vec![tag.to_owned()], "{sql:?}");
    }
}

/// Covers: in the failed-transaction state an empty or comment-only query
/// still gets EmptyQueryResponse ('I'), not 25P02, and the status stays 'E'.
#[tokio::test]
async fn empty_query_in_failed_transaction() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELEC nonsense").await;
    for sql in ["", "-- only a comment", "/* x */"] {
        let messages = raw_query(&mut stream, sql).await;
        let kinds: Vec<u8> = messages.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, vec![b'I', b'Z'], "{sql:?}");
        assert_eq!(status(&messages), b'E', "{sql:?}");
    }
}

/// Covers: a GSSENCRequest (code 80877104) before startup is refused with a
/// single 'N', and a normal startup then completes on the same socket.
#[tokio::test]
async fn gssenc_request_is_refused_then_startup_works() {
    let mut stream = TcpStream::connect(start(8).await).await.expect("tcp");
    let mut request = 8i32.to_be_bytes().to_vec();
    request.extend(80_877_104i32.to_be_bytes());
    stream.write_all(&request).await.expect("gssenc request");
    assert_eq!(stream.read_u8().await.expect("answer"), b'N');
    let messages = raw_startup(&mut stream).await;
    assert_eq!(status(&messages), b'I');
    let reply = raw_query(&mut stream, "SELECT 1").await;
    assert_eq!(tags(&reply), vec!["SELECT 1"]);
}

/// Covers: the failed-transaction rule. After an error inside BEGIN, status is
/// 'E', other statements get 25P02, COMMIT returns the tag ROLLBACK and ends
/// the block (status 'I'), and the row inserted before the error is gone.
#[tokio::test]
async fn failed_transaction_rejects_until_rollback() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE f (id INT PRIMARY KEY)").await;
    assert_eq!(status(&raw_query(&mut stream, "BEGIN").await), b'T');
    raw_query(&mut stream, "INSERT INTO f VALUES (1)").await;
    let failed = raw_query(&mut stream, "SELEC nonsense").await;
    assert_eq!(error_code(&failed).as_deref(), Some("42601"));
    assert_eq!(status(&failed), b'E');
    for sql in ["INSERT INTO f VALUES (2)", "SELECT id FROM f"] {
        let refused = raw_query(&mut stream, sql).await;
        assert_eq!(error_code(&refused).as_deref(), Some("25P02"), "{sql}");
        assert_eq!(status(&refused), b'E');
    }
    let ended = raw_query(&mut stream, "COMMIT").await;
    assert_eq!(tags(&ended), vec!["ROLLBACK".to_owned()]);
    assert_eq!(status(&ended), b'I');
    let after = raw_query(&mut stream, "SELECT id FROM f").await;
    assert_eq!(tags(&after), vec!["SELECT 0".to_owned()], "no row survives");
}

/// Covers: a connection that closes with an open transaction rolls it back
/// and releases its locks. A updates a row inside BEGIN and disconnects
/// without COMMIT; B's update of the same row must then succeed, and A's
/// uncommitted insert must not be visible.
#[tokio::test]
async fn closing_connection_rolls_back_open_transaction() {
    let address = start(8).await;
    let first = connect(address).await.expect("first");
    first
        .simple_query("CREATE TABLE c (id INT PRIMARY KEY, name VARCHAR(20))")
        .await
        .expect("create");
    first
        .simple_query("INSERT INTO c VALUES (1, 'orig')")
        .await
        .expect("insert");
    first.simple_query("BEGIN").await.expect("begin");
    first
        .simple_query("UPDATE c SET name = 'from_a' WHERE id = 1")
        .await
        .expect("update");
    first
        .simple_query("INSERT INTO c VALUES (2, 'from_a')")
        .await
        .expect("insert");
    drop(first);
    let second = connect(address).await.expect("second");
    // The server rolls back on a blocking thread after it notices the close.
    let mut updated = false;
    for _ in 0..20 {
        if second
            .simple_query("UPDATE c SET name = 'from_b' WHERE id = 1")
            .await
            .is_ok()
        {
            updated = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        updated,
        "B's update must not be blocked by A's abandoned transaction"
    );
    let seen = rows(
        second
            .simple_query("SELECT id, name FROM c")
            .await
            .expect("select"),
    );
    assert_eq!(seen.len(), 1, "A's uncommitted insert is gone");
    assert_eq!(seen[0].get(1), Some("from_b"));
}

/// Covers: the accept loop survives accept errors. A fake `accept` fails twice
/// (as ECONNABORTED or EMFILE would) and then succeeds; `accept_until_ok`
/// returns the success instead of ending. It does not prove that `run` hits a
/// real accept error the same way (the OS cannot be made to fail here), only
/// that the helper `run` uses retries with a pause and never gives up.
#[tokio::test]
async fn accept_errors_are_retried() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let started = std::time::Instant::now();
    let value = idb_pgserver::accept_until_ok(|| {
        let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move {
            if call < 2 {
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
            } else {
                Ok(call)
            }
        }
    })
    .await;
    assert_eq!(value, 2, "third call succeeded");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(100),
        "each error pauses before the retry"
    );
}

/// Covers: in the failed-transaction state a syntax error is an error
/// (42601, status stays 'E'), not an empty query. Idle and in-transaction
/// syntax errors give 42601 as well.
#[tokio::test]
async fn syntax_error_in_failed_transaction_is_an_error() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let idle = raw_query(&mut stream, "SELECT (").await;
    assert_eq!(error_code(&idle).as_deref(), Some("42601"));
    assert_eq!(status(&idle), b'I');
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELEC nonsense").await;
    let failed = raw_query(&mut stream, "SELECT (").await;
    assert_eq!(error_code(&failed).as_deref(), Some("42601"));
    assert!(
        !failed.iter().any(|(kind, _)| *kind == b'I'),
        "no EmptyQueryResponse"
    );
    assert_eq!(status(&failed), b'E');
}

/// Covers: transaction commands that do not fit the state get a WARNING and
/// the normal tag, as in Postgres 18, and never fail the transaction. A
/// second BEGIN / START TRANSACTION inside a transaction warns 25001, status
/// stays 'T', and COMMIT keeps the row. COMMIT and ROLLBACK with no
/// transaction warn 25P01 and keep status 'I'. In the failed state BEGIN is
/// 25P02 like any statement.
#[tokio::test]
async fn misplaced_transaction_commands_warn_and_keep_state() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE w (id INT PRIMARY KEY)").await;
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "INSERT INTO w VALUES (1)").await;
    for (sql, tag) in [
        ("BEGIN", "BEGIN"),
        ("START TRANSACTION", "START TRANSACTION"),
    ] {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(notice_code(&reply).as_deref(), Some("25001"), "{sql}");
        assert_eq!(error_code(&reply), None, "{sql}");
        assert_eq!(tags(&reply), vec![tag.to_owned()], "{sql}");
        assert_eq!(status(&reply), b'T', "{sql}");
    }
    let committed = raw_query(&mut stream, "COMMIT").await;
    assert_eq!(tags(&committed), vec!["COMMIT"]);
    assert_eq!(status(&committed), b'I');
    let kept = raw_query(&mut stream, "SELECT id FROM w").await;
    assert_eq!(tags(&kept), vec!["SELECT 1"], "the row survives the COMMIT");
    for sql in ["COMMIT", "ROLLBACK"] {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(notice_code(&reply).as_deref(), Some("25P01"), "{sql}");
        assert_eq!(error_code(&reply), None, "{sql}");
        assert_eq!(tags(&reply), vec![sql.to_owned()], "{sql}");
        assert_eq!(status(&reply), b'I', "{sql}");
    }
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELEC nonsense").await;
    let refused = raw_query(&mut stream, "BEGIN").await;
    assert_eq!(error_code(&refused).as_deref(), Some("25P02"));
    assert_eq!(status(&refused), b'E');
}

fn notice_code(messages: &[Message]) -> Option<String> {
    let (_, body) = messages.iter().find(|(kind, _)| *kind == b'N')?;
    let mut at = 0;
    while body[at] != 0 {
        let field = body[at];
        let (value, next) = cstring_at(body, at + 1);
        if field == b'C' {
            return Some(value);
        }
        at = next;
    }
    None
}

/// Covers: RowDescription carries Postgres's typlen per type (bool 1, int4 4,
/// int8 8, date 4, timestamp 8, others -1) and the type OID.
#[tokio::test]
async fn row_description_type_sizes() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(
        &mut stream,
        "CREATE TABLE z (a INT PRIMARY KEY, b BIGINT, c VARCHAR(5), d CHAR(3), e BOOLEAN, \
         f DECIMAL(10,2), g TIMESTAMP, h DATE)",
    )
    .await;
    let reply = raw_query(&mut stream, "SELECT a, b, c, d, e, f, g, h FROM z").await;
    let (_, body) = reply
        .iter()
        .find(|(kind, _)| *kind == b'T')
        .expect("RowDescription");
    let count = i16::from_be_bytes([body[0], body[1]]);
    let mut at = 2;
    let mut seen = Vec::new();
    for _ in 0..count {
        let (_, next) = cstring_at(body, at);
        let oid = i32::from_be_bytes(body[next + 6..next + 10].try_into().unwrap());
        let size = i16::from_be_bytes(body[next + 10..next + 12].try_into().unwrap());
        seen.push((oid, size));
        at = next + 18;
    }
    assert_eq!(
        seen,
        vec![
            (23, 4),
            (20, 8),
            (1043, -1),
            (1042, -1),
            (16, 1),
            (1700, -1),
            (1114, 8),
            (1082, 4),
        ]
    );
}

/// Covers (DB-01a, E): a float8 column is type OID 701 with typlen 8, and its
/// values travel in Postgres' text form (`float8out`, extra_float_digits 1):
/// 0.1, -0, 1e+20, NaN, as psql shows them.
#[tokio::test]
async fn float8_oid_size_and_text() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(
        &mut stream,
        "CREATE TABLE f (id INT PRIMARY KEY, x DOUBLE PRECISION)",
    )
    .await;
    raw_query(
        &mut stream,
        "INSERT INTO f VALUES (1, 0.1), (2, '-0'), (3, '1e20'), (4, 'NaN')",
    )
    .await;
    let reply = raw_query(&mut stream, "SELECT x FROM f ORDER BY id").await;
    let (_, body) = reply
        .iter()
        .find(|(kind, _)| *kind == b'T')
        .expect("RowDescription");
    let (_, next) = cstring_at(body, 2);
    let oid = i32::from_be_bytes(body[next + 6..next + 10].try_into().unwrap());
    let size = i16::from_be_bytes(body[next + 10..next + 12].try_into().unwrap());
    assert_eq!((oid, size), (701, 8));
    let texts: Vec<String> = reply
        .iter()
        .filter(|(kind, _)| *kind == b'D')
        .map(|(_, row)| {
            let length = i32::from_be_bytes(row[2..6].try_into().unwrap()) as usize;
            String::from_utf8(row[6..6 + length].to_vec()).unwrap()
        })
        .collect();
    assert_eq!(texts, ["0.1", "-0", "1e+20", "NaN"]);
}

/// The (type OID, typlen, atttypmod) of every column in a reply's RowDescription.
fn row_description(messages: &[Message]) -> Vec<(i32, i16, i32)> {
    let (_, body) = messages
        .iter()
        .find(|(kind, _)| *kind == b'T')
        .expect("RowDescription");
    let count = i16::from_be_bytes([body[0], body[1]]);
    let mut at = 2;
    let mut seen = Vec::new();
    for _ in 0..count {
        let (_, next) = cstring_at(body, at);
        let oid = i32::from_be_bytes(body[next + 6..next + 10].try_into().unwrap());
        let size = i16::from_be_bytes(body[next + 10..next + 12].try_into().unwrap());
        let modifier = i32::from_be_bytes(body[next + 12..next + 16].try_into().unwrap());
        seen.push((oid, size, modifier));
        at = next + 18;
    }
    seen
}

/// The message type bytes of a reply, for ordering checks.
fn kinds(messages: &[Message]) -> Vec<u8> {
    messages.iter().map(|(kind, _)| *kind).collect()
}

/// Covers: three statements in one message give three CommandCompletes in
/// order (with the RowDescription and DataRow of the SELECT between its
/// neighbours) and one ReadyForQuery; the implicit transaction commits, so a
/// later message sees the rows. Postgres 18 (psycopg, `select 1; select 2`)
/// answers each statement in order, one result each.
#[tokio::test]
async fn three_statements_in_one_message() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let reply = raw_query(
        &mut stream,
        "CREATE TABLE a (id INT PRIMARY KEY); INSERT INTO a VALUES (1), (2); SELECT id FROM a",
    )
    .await;
    assert_eq!(error_code(&reply), None);
    assert_eq!(tags(&reply), vec!["CREATE TABLE", "INSERT 0 2", "SELECT 2"]);
    assert_eq!(
        kinds(&reply),
        vec![b'C', b'C', b'T', b'D', b'D', b'C', b'Z']
    );
    assert_eq!(status(&reply), b'I');
    let later = raw_query(&mut stream, "SELECT id FROM a").await;
    assert_eq!(tags(&later), vec!["SELECT 2"], "the message committed");
    // Stray semicolons between statements are not statements.
    let reply = raw_query(&mut stream, "SELECT 1;; SELECT 2").await;
    assert_eq!(tags(&reply), vec!["SELECT 1", "SELECT 1"]);
}

/// Covers: an error in statement 2 of 3 undoes statement 1 and skips
/// statement 3, and the status stays idle. Postgres 18 (psycopg, temp table):
/// `insert 3; insert <duplicate>` leaves neither row, SQLSTATE 23505, status IDLE.
#[tokio::test]
async fn error_in_middle_undoes_earlier_and_skips_later() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE e (id INT PRIMARY KEY)").await;
    raw_query(&mut stream, "INSERT INTO e VALUES (1)").await;
    let reply = raw_query(
        &mut stream,
        "INSERT INTO e VALUES (2); INSERT INTO e VALUES (1); INSERT INTO e VALUES (3)",
    )
    .await;
    assert_eq!(error_code(&reply).as_deref(), Some("23505"));
    assert_eq!(
        tags(&reply),
        vec!["INSERT 0 1"],
        "only statement 1 reported"
    );
    assert_eq!(status(&reply), b'I');
    let rows = raw_query(&mut stream, "SELECT id FROM e").await;
    assert_eq!(tags(&rows), vec!["SELECT 1"], "rows 2 and 3 do not exist");
}

/// Covers: a message that holds BEGIN and then fails leaves status 'E' and
/// keeps the block open until ROLLBACK; a statement before the BEGIN belongs to
/// the block too. Postgres 18 (psycopg): `insert 5; begin; insert 6; <error>`
/// answers BEGIN, INSERT 0 1, error, status INERROR, and after ROLLBACK
/// row 5 is gone as well. `insert 7; begin; insert 8` ends in status INTRANS and
/// COMMIT keeps both rows.
#[tokio::test]
async fn begin_inside_message_follows_block_rules() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE b (id INT PRIMARY KEY)").await;
    let failed = raw_query(
        &mut stream,
        "INSERT INTO b VALUES (5); BEGIN; INSERT INTO b VALUES (6); INSERT INTO b VALUES (6)",
    )
    .await;
    assert_eq!(tags(&failed), vec!["INSERT 0 1", "BEGIN", "INSERT 0 1"]);
    assert_eq!(error_code(&failed).as_deref(), Some("23505"));
    assert_eq!(status(&failed), b'E');
    let refused = raw_query(&mut stream, "SELECT id FROM b").await;
    assert_eq!(error_code(&refused).as_deref(), Some("25P02"));
    raw_query(&mut stream, "ROLLBACK").await;
    let none = raw_query(&mut stream, "SELECT id FROM b").await;
    assert_eq!(tags(&none), vec!["SELECT 0"], "5 and 6 are both undone");
    let open = raw_query(
        &mut stream,
        "INSERT INTO b VALUES (7); BEGIN; INSERT INTO b VALUES (8)",
    )
    .await;
    assert_eq!(status(&open), b'T');
    assert_eq!(
        tags(&raw_query(&mut stream, "COMMIT").await),
        vec!["COMMIT"]
    );
    let both = raw_query(&mut stream, "SELECT id FROM b").await;
    assert_eq!(tags(&both), vec!["SELECT 2"]);
}

/// Covers: in a failed block a message acts statement by statement. Postgres
/// 18 (psycopg): `rollback; select 1; select 2` gives ROLLBACK and two results,
/// status IDLE; `select 1; rollback` gives 25P02 only and stays INERROR.
#[tokio::test]
async fn failed_block_with_several_statements() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELECT * FROM missing_table").await;
    let stuck = raw_query(&mut stream, "SELECT 1; ROLLBACK").await;
    assert_eq!(error_code(&stuck).as_deref(), Some("25P02"));
    assert_eq!(tags(&stuck), Vec::<String>::new());
    assert_eq!(status(&stuck), b'E');
    let freed = raw_query(&mut stream, "ROLLBACK; SELECT 1; SELECT 2").await;
    assert_eq!(tags(&freed), vec!["ROLLBACK", "SELECT 1", "SELECT 1"]);
    assert_eq!(status(&freed), b'I');
}

/// Covers: a message of only semicolons and spaces is an EmptyQueryResponse.
/// Pins behavior that existed before DB-36 (pgwire answered it); it passes without DB-36 code.
/// Postgres 18 (psycopg): `;` and ` ; ; ` give EMPTY_QUERY.
#[tokio::test]
async fn semicolon_only_message_is_empty() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    for sql in [";", " ; ; "] {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(kinds(&reply), vec![b'I', b'Z'], "{sql:?}");
    }
}

/// Covers: RowDescription type modifier. Postgres 18 (psycopg, temp table with
/// the same columns): v varchar(5) 9, c char(3) 7, d numeric(10,2) 655366,
/// ts timestamp -1, n bigint -1, id int -1.
#[tokio::test]
async fn row_description_type_modifiers() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(
        &mut stream,
        "CREATE TABLE mo (id INT PRIMARY KEY, v VARCHAR(5), c CHAR(3), d DECIMAL(10,2), \
         ts TIMESTAMP, n BIGINT)",
    )
    .await;
    let reply = raw_query(&mut stream, "SELECT id, v, c, d, ts, n FROM mo").await;
    let modifiers: Vec<i32> = row_description(&reply).iter().map(|f| f.2).collect();
    assert_eq!(modifiers, vec![-1, 9, 7, 655_366, -1, -1]);
}

/// The SQLSTATE of the error that a single statement raises.
async fn sqlstate_of(stream: &mut TcpStream, sql: &str) -> Option<String> {
    error_code(&raw_query(stream, sql).await)
}

/// Covers: SQLSTATE from the error kind. Postgres 18 (psycopg) gave 42P01 for a
/// missing table, 42703 for a missing column, 23505 for a duplicate key, 42601
/// for a syntax error, 25P02 in a failed block. 0A000 is the engine's refusal
/// of a clause it does not build (no Postgres value: Postgres accepts it).
#[tokio::test]
async fn sqlstate_by_error_kind() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE k (id INT PRIMARY KEY, n INT)").await;
    raw_query(&mut stream, "INSERT INTO k VALUES (1, 1)").await;
    raw_query(
        &mut stream,
        "CREATE TABLE nn (id INT PRIMARY KEY, c INT NOT NULL)",
    )
    .await;
    raw_query(&mut stream, "INSERT INTO nn VALUES (1, 5)").await;
    let cases = [
        // DB-46: NOT NULL is 23502 for an INSERT and for an UPDATE (Postgres 18).
        ("INSERT INTO nn VALUES (2, NULL)", "23502"),
        ("UPDATE nn SET c = NULL", "23502"),
        ("SELECT * FROM nosuch", "42P01"),
        ("SELECT nosuch FROM k", "42703"),
        ("INSERT INTO k VALUES (1, 2)", "23505"),
        ("SELEC 1", "42601"),
        ("EXPLAIN ANALYZE SELECT 1", "0A000"),
        // A missing column named like the refusal word is still a missing column
        // (Postgres 18: 42703 for a missing column of any name).
        ("SELECT unsupported FROM k", "42703"),
        ("SELECT nosuch_not_supported FROM k", "42703"),
        // The client's string holds the words of the other mapping: the code
        // follows the engine's message start or the error kind, not the text.
        // (The refusal echoes the statement. DB-22 moved these rows off
        // CREATE VIEW, which now runs.)
        ("COMMENT ON TABLE k IS 'unknown column'", "0A000"),
        ("COMMENT ON TABLE k IS 'column ''x'' not found'", "0A000"),
        ("SELECT 'not supported' FROM nosuch", "42P01"),
        (
            "SELECT 'column ''x'' not found' FROM k WHERE nosuch = 1",
            "42703",
        ),
        // DB-35 answered 0A000: the slice keeps its semicolon, which COPY needs.
        ("COPY k FROM STDIN;", "0A000"),
    ];
    for (sql, code) in cases {
        assert_eq!(
            sqlstate_of(&mut stream, sql).await.as_deref(),
            Some(code),
            "{sql}"
        );
    }
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELECT * FROM nosuch").await;
    assert_eq!(
        sqlstate_of(&mut stream, "SELECT 1").await.as_deref(),
        Some("25P02")
    );
}

/// Covers: 40001 for a write conflict. A takes its snapshot, B updates a row
/// and commits, then A updates the same row. Postgres 18 gives 40001 at
/// REPEATABLE READ for this; the engine's snapshot isolation raises it.
#[tokio::test]
async fn write_conflict_is_serialization_failure() {
    let address = start(8).await;
    let (mut first, _) = raw_connect(address).await;
    let (mut second, _) = raw_connect(address).await;
    raw_query(&mut first, "CREATE TABLE w (id INT PRIMARY KEY, n INT)").await;
    raw_query(&mut first, "INSERT INTO w VALUES (1, 0)").await;
    raw_query(&mut first, "BEGIN").await;
    raw_query(&mut first, "SELECT n FROM w").await;
    raw_query(&mut second, "UPDATE w SET n = 1 WHERE id = 1").await;
    let conflict = raw_query(&mut first, "UPDATE w SET n = 2 WHERE id = 1").await;
    assert_eq!(error_code(&conflict).as_deref(), Some("40001"));
    assert_eq!(status(&conflict), b'E');
}

/// Covers: a parse failure is 42601 whatever its diagnostic says. sqlparser's
/// own messages hold "Unsupported" for `FLUSH` ("Unsupported statement FLUSH")
/// and `KILL foo` ("Unsupported type for KILL"); the old text mapping turned
/// those into 0A000. Postgres 18 (psycopg): `flush` and `kill foo` are 42601.
#[tokio::test]
async fn syntax_error_with_word_unsupported_is_42601() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    for sql in ["FLUSH", "KILL foo"] {
        assert_eq!(
            sqlstate_of(&mut stream, sql).await.as_deref(),
            Some("42601"),
            "{sql}"
        );
    }
}

/// Covers: startup parameters the server does not honor are refused with FATAL
/// 0A000; the ones psql and psycopg always send are accepted. Postgres 18
/// honors `options` (`-c default_transaction_read_only=on` shows `on`) and
/// `client_encoding=LATIN1`, which is why they must not be stored silently here.
#[tokio::test]
async fn unhonored_startup_parameters_are_refused() {
    let address = start(8).await;
    let refused = [
        "options\0-c default_transaction_read_only=on\0",
        "client_encoding\0LATIN1\0",
        "DateStyle\0German\0",
        "replication\0true\0",
        "search_path\0x\0",
        "TimeZone\0US/Eastern\0",
        "timezone\0US/Eastern\0",
    ];
    for extra in refused {
        let mut stream = TcpStream::connect(address).await.expect("tcp");
        let parameters = format!("user\0postgres\0database\0postgres\0{extra}\0");
        let reply = raw_startup_with(&mut stream, &parameters).await;
        assert_eq!(error_code(&reply).as_deref(), Some("0A000"), "{extra:?}");
        let (_, body) = reply.last().expect("error");
        assert!(
            String::from_utf8_lossy(body).contains("FATAL"),
            "{extra:?} is FATAL"
        );
        // Postgres closes after the error: no ReadyForQuery follows.
        let mut rest = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut rest),
        )
        .await
        .expect("the server closes")
        .expect("clean close");
        assert!(rest.is_empty(), "{extra:?}: nothing after the error");
    }
    let mut stream = TcpStream::connect(address).await.expect("tcp");
    let parameters = "user\0postgres\0database\0postgres\0application_name\0psql\0\
        client_encoding\0UTF8\0DateStyle\0ISO\0timezone\0UTC\0TimeZone\0Etc/UTC\0extra_float_digits\x003\0\
        replication\0false\0\0";
    let reply = raw_startup_with(&mut stream, parameters).await;
    assert_eq!(status(&reply), b'I', "the usual client parameters connect");
}

/// Covers: COMMIT AND CHAIN is not a plain COMMIT. Idle and in a transaction
/// the engine refuses it (0A000) with no warning shortcut; in a failed block it
/// is refused too and the block stays failed. (Postgres itself answers
/// 25P01 idle and rolls back with a new block when failed; this server
/// refuses chaining instead, per the DB-36 spec.)
#[tokio::test]
async fn commit_and_chain_is_refused_in_every_state() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let idle = raw_query(&mut stream, "COMMIT AND CHAIN").await;
    assert_eq!(error_code(&idle).as_deref(), Some("0A000"));
    assert_eq!(notice_code(&idle), None);
    assert_eq!(status(&idle), b'I');
    raw_query(&mut stream, "BEGIN").await;
    let open = raw_query(&mut stream, "COMMIT AND CHAIN").await;
    assert_eq!(error_code(&open).as_deref(), Some("0A000"));
    assert_eq!(status(&open), b'E', "the refusal fails the block");
    let failed = raw_query(&mut stream, "COMMIT AND CHAIN").await;
    assert_eq!(error_code(&failed).as_deref(), Some("0A000"));
    assert_eq!(tags(&failed), Vec::<String>::new());
    assert_eq!(status(&failed), b'E', "still failed, not rolled back");
    let ended = raw_query(&mut stream, "ROLLBACK").await;
    assert_eq!(status(&ended), b'I');
}

/// Covers: BEGIN with a mode inside a transaction is not the plain-BEGIN
/// warning: it goes to the engine, which refuses the mode (0A000), and the
/// block fails. (Postgres warns 25001 here; the spec sends modes to the engine.)
#[tokio::test]
async fn begin_read_only_in_transaction_is_refused() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "BEGIN").await;
    let reply = raw_query(&mut stream, "BEGIN READ ONLY").await;
    assert_eq!(error_code(&reply).as_deref(), Some("0A000"));
    assert_eq!(notice_code(&reply), None);
    assert_eq!(status(&reply), b'E');
    // In the failed state every statement but the ROLLBACK/COMMIT forms is
    // 25P02, a mode included (Postgres 18 does the same).
    let failed = raw_query(&mut stream, "BEGIN READ ONLY").await;
    assert_eq!(error_code(&failed).as_deref(), Some("25P02"));
    assert_eq!(status(&failed), b'E');
}

/// Pins behavior that existed before DB-36 (the tags came from the parsed kind);
/// it passes without DB-36 code.
/// Covers: the plain spellings that take the transaction shortcuts and their
/// tags. Postgres 18 (psycopg): END is COMMIT, BEGIN WORK
/// is BEGIN, COMMIT TRANSACTION is COMMIT, ROLLBACK WORK is ROLLBACK. (ABORT is Postgres's too, but sqlparser 0.50 does
/// not parse it, so it is a 42601 here.)
#[tokio::test]
async fn plain_transaction_spellings() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    for (sql, tag) in [
        ("BEGIN WORK", "BEGIN"),
        ("END", "COMMIT"),
        ("BEGIN", "BEGIN"),
        ("ROLLBACK", "ROLLBACK"),
        ("BEGIN", "BEGIN"),
        ("COMMIT TRANSACTION", "COMMIT"),
        ("BEGIN", "BEGIN"),
        ("ROLLBACK WORK", "ROLLBACK"),
    ] {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(tags(&reply), vec![tag], "{sql}");
        assert_eq!(error_code(&reply), None, "{sql}");
    }
}

/// The text of the first column of the first DataRow in a reply.
fn first_cell(messages: &[Message]) -> String {
    let (_, body) = messages
        .iter()
        .find(|(kind, _)| *kind == b'D')
        .expect("a DataRow");
    let length = usize::try_from(i32::from_be_bytes(body[2..6].try_into().unwrap())).unwrap();
    String::from_utf8(body[6..6 + length].to_vec()).expect("UTF-8 cell")
}

/// Covers: a statement that parses but the engine does not build (`DROP VIEW`)
/// is answered with an ErrorResponse 0A000 and ReadyForQuery, and the
/// connection keeps working. A PIN against DB-35, which only looked the tag up
/// after the engine accepted a statement; it guards the first DB-36 commit
/// (257897d), which looked the tag up before the engine and panicked here. No
/// statement kind that the binder accepts lacks a `command_name` arm. (Postgres
/// refuses DROP SEQUENCE of a table with 42809; 0A000 is this server's refusal
/// of every DROP kind but TABLE and VIEW. DB-22 moved this off DROP VIEW,
/// which now runs.)
#[tokio::test]
async fn unsupported_statement_kind_is_refused_not_fatal() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE d (id INT PRIMARY KEY)").await;
    let reply = raw_query(&mut stream, "DROP SEQUENCE d").await;
    assert_eq!(error_code(&reply).as_deref(), Some("0A000"));
    assert_eq!(status(&reply), b'I');
    let again = raw_query(&mut stream, "SELECT id FROM d").await;
    assert_eq!(tags(&again), vec!["SELECT 0"]);
}

/// Covers: the view tags (DB-22) as Postgres 18 sends them: `CREATE VIEW` for
/// CREATE VIEW and for CREATE OR REPLACE VIEW, `DROP VIEW` for DROP VIEW, and
/// a SELECT through the view.
#[tokio::test]
async fn view_tags() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE vt (id INT PRIMARY KEY)").await;
    raw_query(&mut stream, "INSERT INTO vt VALUES (1), (2)").await;
    let create = raw_query(&mut stream, "CREATE VIEW vv AS SELECT id FROM vt").await;
    assert_eq!(tags(&create), vec!["CREATE VIEW"]);
    let replace = "CREATE OR REPLACE VIEW vv AS SELECT id FROM vt WHERE id > 1";
    assert_eq!(
        tags(&raw_query(&mut stream, replace).await),
        vec!["CREATE VIEW"]
    );
    let read = raw_query(&mut stream, "SELECT id FROM vv").await;
    assert_eq!(tags(&read), vec!["SELECT 1"]);
    let drop = raw_query(&mut stream, "DROP VIEW vv").await;
    assert_eq!(tags(&drop), vec!["DROP VIEW"]);
    assert_eq!(status(&drop), b'I');
}

/// Covers: the command tags of the DDL statements DB-06 builds, as Postgres 18
/// sends them: `CREATE TABLE` for a CREATE TABLE IF NOT EXISTS (also when the
/// table exists), `TRUNCATE TABLE`, and `DROP TABLE` (also for IF EXISTS on a
/// missing table).
#[tokio::test]
async fn drop_truncate_and_if_not_exists_tags() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let create = "CREATE TABLE IF NOT EXISTS g (id INT PRIMARY KEY)";
    assert_eq!(
        tags(&raw_query(&mut stream, create).await),
        vec!["CREATE TABLE"]
    );
    assert_eq!(
        tags(&raw_query(&mut stream, create).await),
        vec!["CREATE TABLE"]
    );
    raw_query(&mut stream, "INSERT INTO g VALUES (1)").await;
    let truncate = raw_query(&mut stream, "TRUNCATE TABLE g").await;
    assert_eq!(tags(&truncate), vec!["TRUNCATE TABLE"]);
    let drop = raw_query(&mut stream, "DROP TABLE IF EXISTS g").await;
    assert_eq!(tags(&drop), vec!["DROP TABLE"]);
    let again = raw_query(&mut stream, "DROP TABLE IF EXISTS g").await;
    assert_eq!(tags(&again), vec!["DROP TABLE"]);
}

/// Covers: extended-protocol messages with no Parse before them. Each of
/// Describe, Bind and Execute of a statement that does not exist is sent on its
/// own, followed by Sync (pgwire discards everything after an error until
/// Sync, so one packet would never reach Bind or Execute). Each gets an error
/// and ReadyForQuery, never a panic; the connection keeps working. A PIN: it
/// passes without any DB-36 change (pgwire answers these by itself).
#[tokio::test]
async fn extended_messages_without_parse_do_not_panic() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    let messages: [&[u8]; 3] = [
        // Describe statement "".
        &[b'D', 0, 0, 0, 6, b'S', 0],
        // Bind portal "" to statement "", no formats, no parameters.
        &[b'B', 0, 0, 0, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        // Execute portal "", no row limit.
        &[b'E', 0, 0, 0, 9, 0, 0, 0, 0, 0],
    ];
    for message in messages {
        let mut packet = message.to_vec();
        packet.extend([b'S', 0, 0, 0, 4]);
        stream.write_all(&packet).await.expect("extended message");
        let reply = read_until_ready(&mut stream).await;
        assert!(
            error_code(&reply).is_some(),
            "{message:?}: an error, not a hangup"
        );
    }
    let after = raw_query(&mut stream, "SELECT 1").await;
    assert_eq!(tags(&after), vec!["SELECT 1"]);
}

/// Covers: the engine gets the client's own text of every statement. String
/// data, a semicolon in a string, in a `--` comment and in a `/* */` comment,
/// a multi-byte literal before the next statement, a trailing semicolon and
/// `;;` all keep their bytes and the statement count. (Postgres stores the
/// literal bytes as written; checked by reading the SQL rules, not by a run.)
#[tokio::test]
async fn statement_text_reaches_the_engine_unchanged() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(
        &mut stream,
        "CREATE TABLE x (id INT PRIMARY KEY, name VARCHAR(40))",
    )
    .await;
    let cases = [
        // Four quotes inside the literal are two quote characters: O''Brien.
        (
            "INSERT INTO x VALUES (1, 'O''''Brien'); SELECT name FROM x WHERE id = 1",
            "O''Brien",
        ),
        (
            "INSERT INTO x VALUES (2, 'a;b'); SELECT name FROM x WHERE id = 2",
            "a;b",
        ),
        (
            "INSERT INTO x VALUES (3, 'c'); -- ; 'x\nSELECT name FROM x WHERE id = 3",
            "c",
        ),
        (
            "INSERT INTO x VALUES (4, 'd') /* ; */ ; SELECT name FROM x WHERE id = 4",
            "d",
        ),
        (
            "INSERT INTO x VALUES (5, 'h\u{e9}llo \u{65e5}\u{672c}'); SELECT name FROM x WHERE id = 5",
            "h\u{e9}llo \u{65e5}\u{672c}",
        ),
        (
            "INSERT INTO x VALUES (6, 'f');; SELECT name FROM x WHERE id = 6;",
            "f",
        ),
    ];
    for (sql, expected) in cases {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(error_code(&reply), None, "{sql}");
        assert_eq!(tags(&reply).len(), 2, "{sql}");
        assert_eq!(first_cell(&reply), expected, "{sql}");
    }
}

/// Covers: COMMIT or ROLLBACK inside the implicit transaction of a message
/// ends it. Postgres 18 (psycopg, temp table): `insert 1; rollback` gives
/// INSERT 0 1, ROLLBACK (WARNING 25P01) and no row; `insert 2; commit; insert 3;
/// <dup of 2>` leaves row 2 only; `insert 4; rollback; insert 5` leaves rows
/// 2 and 5; every status IDLE.
#[tokio::test]
async fn commit_and_rollback_inside_implicit_transaction() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE i (id INT PRIMARY KEY)").await;
    let reply = raw_query(&mut stream, "INSERT INTO i VALUES (1); ROLLBACK").await;
    assert_eq!(tags(&reply), vec!["INSERT 0 1", "ROLLBACK"]);
    assert_eq!(notice_code(&reply).as_deref(), Some("25P01"));
    assert_eq!(status(&reply), b'I');
    let rows = raw_query(&mut stream, "SELECT id FROM i").await;
    assert_eq!(tags(&rows), vec!["SELECT 0"]);
    let reply = raw_query(
        &mut stream,
        "INSERT INTO i VALUES (2); COMMIT; INSERT INTO i VALUES (3); INSERT INTO i VALUES (2)",
    )
    .await;
    assert_eq!(tags(&reply), vec!["INSERT 0 1", "COMMIT", "INSERT 0 1"]);
    assert_eq!(error_code(&reply).as_deref(), Some("23505"));
    assert_eq!(status(&reply), b'I');
    let rows = raw_query(&mut stream, "SELECT id FROM i").await;
    assert_eq!(tags(&rows), vec!["SELECT 1"], "row 2 only");
    let reply = raw_query(
        &mut stream,
        "INSERT INTO i VALUES (4); ROLLBACK; INSERT INTO i VALUES (5)",
    )
    .await;
    assert_eq!(tags(&reply), vec!["INSERT 0 1", "ROLLBACK", "INSERT 0 1"]);
    assert_eq!(status(&reply), b'I');
    let rows = raw_query(&mut stream, "SELECT id FROM i ORDER BY id").await;
    assert_eq!(tags(&rows), vec!["SELECT 2"], "rows 2 and 5");
}

/// Covers: after a block ends inside a message, the rest is a new implicit
/// transaction. Postgres 18 (psycopg, temp table with row 1): after BEGIN, the
/// message `commit; insert 2; insert 1(dup)` answers COMMIT, INSERT 0 1, 23505,
/// status IDLE, and row 2 is gone; the same with `rollback`, and from a failed
/// block.
#[tokio::test]
async fn rest_of_message_after_block_end_is_implicit() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE r (id INT PRIMARY KEY)").await;
    raw_query(&mut stream, "INSERT INTO r VALUES (1)").await;
    for (n, end) in [(2, "COMMIT"), (3, "ROLLBACK")] {
        raw_query(&mut stream, "BEGIN").await;
        let sql = format!("{end}; INSERT INTO r VALUES ({n}); INSERT INTO r VALUES (1)");
        let reply = raw_query(&mut stream, &sql).await;
        assert_eq!(tags(&reply), vec![end, "INSERT 0 1"], "{end}");
        assert_eq!(error_code(&reply).as_deref(), Some("23505"), "{end}");
        assert_eq!(status(&reply), b'I', "{end}");
    }
    raw_query(&mut stream, "BEGIN").await;
    raw_query(&mut stream, "SELECT * FROM missing_table").await;
    let reply = raw_query(
        &mut stream,
        "ROLLBACK; INSERT INTO r VALUES (5); INSERT INTO r VALUES (1)",
    )
    .await;
    assert_eq!(error_code(&reply).as_deref(), Some("23505"));
    assert_eq!(status(&reply), b'I');
    let rows = raw_query(&mut stream, "SELECT id FROM r").await;
    assert_eq!(tags(&rows), vec!["SELECT 1"], "only row 1 remains");
}

/// Covers: a startup `application_name` comes back as a ParameterStatus with
/// the client's value. Postgres 18 (psycopg `conn.info.parameter_status`) sends
/// `myapp` for `application_name=myapp`.
#[tokio::test]
async fn application_name_is_reported() {
    let mut stream = TcpStream::connect(start(8).await).await.expect("tcp");
    let messages = raw_startup_with(
        &mut stream,
        "user\0postgres\0database\0postgres\0application_name\0myapp\0\0",
    )
    .await;
    let seen = messages.iter().find_map(|(kind, body)| {
        let (name, next) = cstring_at(body, 0);
        (*kind == b'S' && name == "application_name").then(|| cstring_at(body, next).0)
    });
    assert_eq!(seen.as_deref(), Some("myapp"));
}

/// Covers: a message that the parser only partly reads runs nothing. sqlparser
/// stops its statement loop at an `END` keyword that follows a statement and
/// drops the rest (`COMMIT END` parses as COMMIT). Postgres 18 (psycopg) gives
/// 42601 for `commit end` and `select 1 garbage garbage`, and runs nothing of
/// a message that fails to parse. The status stays as it was.
#[tokio::test]
async fn partly_parsed_message_runs_nothing() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE pp (id INT PRIMARY KEY)").await;
    for sql in [
        "BEGIN; INSERT INTO pp VALUES (1); COMMIT END;",
        "INSERT INTO pp VALUES (2) END",
        "COMMIT END",
        "SELECT 1 garbage garbage",
        "COMMIT END; SELECT 1",
        "SELECT 1; COMMIT END",
        "INSERT INTO pp VALUES (3) END; SELECT 1",
    ] {
        let reply = raw_query(&mut stream, sql).await;
        assert_eq!(error_code(&reply).as_deref(), Some("42601"), "{sql}");
        assert_eq!(tags(&reply), Vec::<String>::new(), "{sql}");
        assert_eq!(status(&reply), b'I', "{sql}");
    }
    let rows = raw_query(&mut stream, "SELECT id FROM pp").await;
    assert_eq!(tags(&rows), vec!["SELECT 0"], "nothing ran");
}
