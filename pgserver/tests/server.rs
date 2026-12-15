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
    assert_eq!(state, "XX000");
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
    let parameters = b"user\0postgres\0database\0postgres\0\0";
    let mut packet = Vec::new();
    packet.extend(((parameters.len() + 8) as i32).to_be_bytes());
    packet.extend(196_608i32.to_be_bytes());
    packet.extend(parameters);
    stream.write_all(&packet).await.expect("startup");
    read_until_ready(stream).await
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

/// Covers: the ParameterStatus values sent at startup (all seven), plus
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

/// Covers: a message with several statements is refused as a whole with
/// 0A000, before anything runs and before the failed-transaction rule, in the
/// idle, in-transaction and failed states. The status byte and the data stay
/// as they were.
#[tokio::test]
async fn several_statements_are_refused_in_every_state() {
    let (mut stream, _) = raw_connect(start(8).await).await;
    raw_query(&mut stream, "CREATE TABLE m (id INT PRIMARY KEY)").await;
    let count = |messages: &[Message]| tags(messages);
    // Idle.
    let refused = raw_query(
        &mut stream,
        "INSERT INTO m VALUES (1); INSERT INTO m VALUES (2)",
    )
    .await;
    assert_eq!(error_code(&refused).as_deref(), Some("0A000"));
    assert_eq!(status(&refused), b'I');
    assert_eq!(
        count(&raw_query(&mut stream, "SELECT id FROM m").await),
        vec!["SELECT 0"]
    );
    // In a transaction: still 'T', the transaction still open and usable.
    raw_query(&mut stream, "BEGIN").await;
    let refused = raw_query(&mut stream, "ROLLBACK; INSERT INTO m VALUES (1)").await;
    assert_eq!(error_code(&refused).as_deref(), Some("0A000"));
    assert_eq!(status(&refused), b'T');
    let inserted = raw_query(&mut stream, "INSERT INTO m VALUES (5)").await;
    assert_eq!(status(&inserted), b'T');
    assert_eq!(
        count(&raw_query(&mut stream, "ROLLBACK").await),
        vec!["ROLLBACK"]
    );
    // Failed: the refusal does not roll back and does not run the INSERT.
    raw_query(&mut stream, "BEGIN").await;
    let failed = raw_query(&mut stream, "SELEC nonsense").await;
    assert_eq!(status(&failed), b'E');
    let refused = raw_query(&mut stream, "ROLLBACK; INSERT INTO m VALUES (1)").await;
    assert_eq!(error_code(&refused).as_deref(), Some("0A000"));
    assert_eq!(tags(&refused), Vec::<String>::new(), "nothing ran");
    assert_eq!(status(&refused), b'E', "still failed, not rolled back");
    let still = raw_query(&mut stream, "SELECT id FROM m").await;
    assert_eq!(error_code(&still).as_deref(), Some("25P02"));
    assert_eq!(
        count(&raw_query(&mut stream, "ROLLBACK").await),
        vec!["ROLLBACK"]
    );
    assert_eq!(
        count(&raw_query(&mut stream, "SELECT id FROM m").await),
        vec!["SELECT 0"]
    );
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
