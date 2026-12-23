//! Tests for the task that writes the jobs into the database.
//!
//! The tests only run when TEST_DATABASE_URL points to a PostgreSQL database,
//! for example through `scripts/with-test-db.sh cargo test`. They share one
//! database and one table, so every test uses a pool name of its own and only
//! looks at the rows with that name.

mod common;

use async_std::future::timeout;
use async_std::task;
use common::*;
use diesel::prelude::*;
use diesel_migrations::MigrationHarness;
use std::time::Duration;
use stratum_observer::database::{
    connect_and_migrate, db_writer_task, DISCARD_BACKLOG_AFTER_ATTEMPTS, MIGRATIONS,
    MIGRATION_LOCK_KEY, MIGRATION_LOCK_TIMEOUT,
};
use stratum_observer::schema::job_updates;
use stratum_observer::types::{JobUpdate, NewJobUpdate, StoredJobUpdate};

/// How long a test waits for the writer task to get its work done.
const WAIT: Duration = Duration::from_secs(10);
/// A short wait, so the tests do not sit around for the three seconds the tool
/// waits in production.
const RETRY_DELAY: Duration = Duration::from_millis(20);

/// The database to test against, or None when there is none, in which case the
/// test says so and does nothing.
fn test_database_url() -> Option<String> {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            println!("skipped: TEST_DATABASE_URL not set");
            None
        }
    }
}

/// Opens a connection to the test database. The first caller creates the table
/// the tests share.
fn connect(db_url: &str) -> PgConnection {
    static MIGRATED: std::sync::Once = std::sync::Once::new();
    let mut conn = PgConnection::establish(db_url).expect("the test database should be reachable");
    MIGRATED.call_once(|| {
        conn.run_pending_migrations(MIGRATIONS)
            .expect("the migrations should run");
    });
    conn
}

/// The rows of one pool, oldest first.
fn rows_of_pool(conn: &mut PgConnection, pool_name: &str) -> Vec<StoredJobUpdate> {
    job_updates::table
        .filter(job_updates::pool.eq(pool_name))
        .order(job_updates::id.asc())
        .select(StoredJobUpdate::as_select())
        .load(conn)
        .expect("reading the rows back should work")
}

/// Waits until the pool has at least the given number of rows.
async fn wait_for_rows(
    conn: &mut PgConnection,
    pool_name: &str,
    count: usize,
) -> Vec<StoredJobUpdate> {
    let start = std::time::Instant::now();
    loop {
        let rows = rows_of_pool(conn, pool_name);
        if rows.len() >= count {
            return rows;
        }
        assert!(
            start.elapsed() < WAIT,
            "only {} of {} rows of '{}' showed up in the database",
            rows.len(),
            count,
            pool_name
        );
        task::sleep(Duration::from_millis(20)).await;
    }
}

/// Checks that the row holds what the job says.
fn assert_row_matches_job(row: &StoredJobUpdate, job: &JobUpdate<'_>) {
    let expected = NewJobUpdate::from(job.clone());
    assert_eq!(
        row.timestamp.and_utc().timestamp(),
        job.timestamp.timestamp(),
        "timestamp"
    );
    assert_eq!(row.pool, expected.pool);
    assert_eq!(
        row.merkle_branches,
        expected
            .merkle_branches
            .iter()
            .map(|branch| Some(branch.clone()))
            .collect::<Vec<Option<Vec<u8>>>>(),
        "merkle_branches"
    );
    assert_eq!(row.header_version, expected.header_version);
    assert_eq!(row.header_bits, expected.header_bits);
    assert_eq!(row.header_time, expected.header_time);
    assert_eq!(row.header_prev_hash, expected.header_prev_hash);
    assert_eq!(row.extranonce1, expected.extranonce1);
    assert_eq!(row.extranonce2_size, expected.extranonce2_size);
    assert_eq!(row.clean_jobs, expected.clean_jobs);
    assert_eq!(row.coinbase_raw, expected.coinbase_raw);
    assert_eq!(row.coinbase_value, expected.coinbase_value);
    assert_eq!(row.coinbase_output_count, expected.coinbase_output_count);
    assert_eq!(row.coinbase_tag, expected.coinbase_tag);
    assert_eq!(row.coinbase_height, expected.coinbase_height);
}

/// A database that cannot be reached is tried again and again, as it may come
/// back. Once nobody sends jobs anymore and none are left, there is nothing to
/// wait for and the writer stops.
#[async_std::test]
async fn test_an_unreachable_database_is_retried() {
    // Port 1 is not open, so the writer cannot reach a database at all. No
    // test database is needed for this.
    let db_url = "postgres://127.0.0.1:1/nothing".to_string();

    let (sender, receiver) = async_channel::unbounded();
    sender
        .send(real_block_job(&unique_name("pool")))
        .await
        .unwrap();

    // The writer runs on a thread of its own and says so when it returns. A
    // writer that tries again and again without ever waiting keeps only that
    // thread busy, so this test can still give up on it. A writer that panics
    // drops the sender of `stopped` without sending, which fails the test,
    // too.
    let (stopped_sender, stopped) = async_channel::bounded(1);
    std::thread::spawn(move || {
        task::block_on(db_writer_task(receiver, &db_url, RETRY_DELAY));
        let _ = stopped_sender.send_blocking(());
    });

    // Long enough for several attempts.
    task::sleep(Duration::from_millis(300)).await;
    match stopped.try_recv() {
        Err(async_channel::TryRecvError::Empty) => (),
        Ok(()) => panic!("the writer should keep trying the database while jobs may still come"),
        Err(async_channel::TryRecvError::Closed) => panic!("the writer should not panic"),
    }

    // Nobody sends jobs anymore, for example because the main task stopped.
    drop(sender);
    timeout(WAIT, stopped.recv())
        .await
        .expect("the writer should stop once nobody sends jobs anymore")
        .expect("the writer should not panic");
}

#[async_std::test]
async fn test_jobs_are_written_to_the_database() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");

    let first_job = real_block_job(&pool);
    let mut second_job = real_block_job(&pool);
    second_job.timestamp = second_job.timestamp + chrono::TimeDelta::seconds(30);

    let (sender, receiver) = async_channel::unbounded();
    sender.send(first_job.clone()).await.unwrap();
    sender.send(second_job.clone()).await.unwrap();
    let url = db_url.clone();
    task::spawn(async move { db_writer_task(receiver, &url, RETRY_DELAY).await });

    let rows = wait_for_rows(&mut conn, &pool, 2).await;
    assert_eq!(rows.len(), 2, "exactly the two jobs should be stored");

    // Every column holds what the job says, the real values of block 856740.
    assert_row_matches_job(&rows[0], &first_job);
    assert_row_matches_job(&rows[1], &second_job);

    assert_eq!(rows[0].coinbase_height, BLOCK_HEIGHT as i64);
    assert_eq!(rows[0].coinbase_tag, COINBASE_TAG);
    assert_eq!(rows[0].coinbase_value, COINBASE_VALUE as i64);
    assert_eq!(rows[0].coinbase_output_count, COINBASE_OUTPUT_COUNT);
    assert_eq!(
        stratum_observer::utils::encode_hex(&rows[0].coinbase_raw),
        COINBASE_RAW
    );
    assert_eq!(rows[0].header_prev_hash, PREV_HASH_DISPLAYED);
    assert_eq!(rows[0].header_version, HEADER_VERSION as i64);
    assert_eq!(rows[0].header_bits, HEADER_BITS as i64);
    assert_eq!(rows[0].header_time, HEADER_TIME as i64);
    assert_eq!(
        rows[0].extranonce1,
        stratum_observer::utils::decode_hex(EXTRANONCE1).unwrap()
    );
    assert_eq!(rows[0].extranonce2_size, EXTRANONCE2_SIZE as i32);
    assert!(rows[0].clean_jobs);
    assert_eq!(rows[0].merkle_branches.len(), 2);
    assert_eq!(
        rows[1].timestamp.and_utc().timestamp(),
        rows[0].timestamp.and_utc().timestamp() + 30
    );
}

/// The log lines the tasks in this test binary wrote, so a test can check what
/// an operator would see. All tests write into the same list, and the writers
/// of several tests may well write the same line, so every line comes with the
/// task that wrote it and a test only looks at the lines of its own writer.
static LOG_LINES: std::sync::Mutex<Vec<(Option<task::TaskId>, String)>> =
    std::sync::Mutex::new(Vec::new());

struct CollectingLogger;

impl log::Log for CollectingLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            // The writer logs from its own task, so the task that is running
            // right now is the one the line is about.
            let writer = task::try_current().map(|task| task.id());
            LOG_LINES
                .lock()
                .expect("the log lines should not be poisoned")
                .push((writer, record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

/// Starts collecting the log lines, unless that already happened.
fn collect_log_lines() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        log::set_boxed_logger(Box::new(CollectingLogger)).expect("nothing else should log here");
        log::set_max_level(log::LevelFilter::Error);
    });
}

/// The collected log lines of the given writer that hold the given text.
fn log_lines_with(writer: task::TaskId, text: &str) -> Vec<String> {
    LOG_LINES
        .lock()
        .expect("the log lines should not be poisoned")
        .iter()
        .filter(|(task, line)| *task == Some(writer) && line.contains(text))
        .map(|(_, line)| line.clone())
        .collect()
}

/// The advisory lock the tests take while they change the table they share.
/// Any number does, as long as every test here picks the same one; these
/// bytes spell out "TESTDDL".
const TABLE_CHANGE_LOCK_KEY: i64 = 0x0054_4553_5444_444c;

/// Runs a statement that changes the table the tests share, or who may write
/// it, with the tests taking turns. PostgreSQL refuses two changes of the same
/// table at the same time with "tuple concurrently updated", and the tests run
/// next to each other, so without taking turns they fail over each other's
/// changes every now and then.
fn change_table(conn: &mut PgConnection, statement: &str) -> QueryResult<usize> {
    diesel::sql_query("SELECT pg_advisory_lock($1)")
        .bind::<diesel::sql_types::BigInt, _>(TABLE_CHANGE_LOCK_KEY)
        .execute(conn)
        .expect("taking the lock for a change of the table should work");
    let changed = diesel::sql_query(statement).execute(conn);
    diesel::sql_query("SELECT pg_advisory_unlock($1)")
        .bind::<diesel::sql_types::BigInt, _>(TABLE_CHANGE_LOCK_KEY)
        .execute(conn)
        .expect("giving the lock for a change of the table back should work");
    changed
}

/// A check constraint the jobs of one pool do not pass, so the database
/// refuses exactly those rows the way it refuses a row that is already there
/// or one that holds a value a column does not allow. The rows of the tests
/// running next to it pass the check and are taken as before.
struct RefusingConstraint {
    name: String,
}

impl RefusingConstraint {
    fn install(conn: &mut PgConnection, pool_name: &str) -> RefusingConstraint {
        let name = unique_name("refuse").replace('-', "_");
        // NOT VALID, so adding it does not read the rows already in the table.
        // New rows are checked either way.
        change_table(
            conn,
            &format!(
                "ALTER TABLE job_updates ADD CONSTRAINT {name} \
                 CHECK (pool <> '{pool_name}') NOT VALID"
            ),
        )
        .expect("adding the check constraint should work");
        RefusingConstraint { name }
    }

    fn remove(self, conn: &mut PgConnection) {
        let _ = change_table(
            conn,
            &format!("ALTER TABLE job_updates DROP CONSTRAINT {}", self.name),
        );
    }
}

/// A job the database refuses because of the row itself is the only job that
/// is given up on. The ones waiting behind it are written.
#[async_std::test]
async fn test_a_refused_job_does_not_drop_the_queued_jobs() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    collect_log_lines();
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    let refused_pool = format!("{}-refused", pool);
    let constraint = RefusingConstraint::install(&mut conn, &refused_pool);

    // All three jobs are queued before the task starts, so the good job that
    // comes last is waiting in the channel while the refused one fails.
    let (sender, receiver) = async_channel::unbounded();
    sender.send(real_block_job(&pool)).await.unwrap();
    sender.send(real_block_job(&refused_pool)).await.unwrap();
    sender.send(real_block_job(&pool)).await.unwrap();
    let url = db_url.clone();
    let writer = task::spawn(async move { db_writer_task(receiver, &url, RETRY_DELAY).await })
        .task()
        .id();

    let rows = wait_for_rows(&mut conn, &pool, 2).await;
    assert_eq!(
        rows.len(),
        2,
        "only the refused job should be lost, not the ones queued behind it"
    );
    assert!(
        rows_of_pool(&mut conn, &refused_pool).is_empty(),
        "the refused job should not be in the database"
    );

    // The log says which job was dropped and how many jobs have been dropped
    // since the writer started, so the loss is more than one line in a flood.
    let dropped = log_lines_with(writer, &refused_pool);
    assert_eq!(
        dropped.len(),
        1,
        "the dropped job should be in the log once: {:?}",
        dropped
    );
    assert!(
        dropped[0].contains("(jobs dropped so far: 1)"),
        "the log should count the dropped jobs: {}",
        dropped[0]
    );

    constraint.remove(&mut conn);
}

/// Makes the database refuse the rows of one pool with a message and a
/// SQLSTATE of our choosing, so a test can stage the failure a real database
/// reports without touching the rows of the tests running next to it.
struct RefusingTrigger {
    name: String,
}

impl RefusingTrigger {
    fn install(
        conn: &mut PgConnection,
        pool_name: &str,
        message: &str,
        sql_state: &str,
    ) -> RefusingTrigger {
        let name = unique_name("refuse").replace('-', "_");
        change_table(
            conn,
            &format!(
                "CREATE FUNCTION {name}() RETURNS trigger AS $$ BEGIN \
                 IF NEW.pool = '{pool_name}' THEN \
                 RAISE EXCEPTION '{message}' USING ERRCODE = '{sql_state}'; \
                 END IF; RETURN NEW; END; $$ LANGUAGE plpgsql"
            ),
        )
        .expect("creating the trigger function should work");
        change_table(
            conn,
            &format!(
                "CREATE TRIGGER {name} BEFORE INSERT ON job_updates \
                 FOR EACH ROW EXECUTE FUNCTION {name}()"
            ),
        )
        .expect("creating the trigger should work");
        RefusingTrigger { name }
    }

    fn remove(self, conn: &mut PgConnection) {
        let _ = change_table(conn, &format!("DROP TRIGGER {} ON job_updates", self.name));
        let _ = change_table(conn, &format!("DROP FUNCTION {}()", self.name));
    }
}

/// A delay long enough that a test can look at the jobs waiting between two
/// attempts of the writer, and that the backlog is not thrown away while it
/// does.
const SLOW_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Waits until the writer has taken the first job out of the channel, and
/// then checks that the given number of jobs stays in it for a while. A writer
/// that dropped the jobs it cannot write would empty the channel within
/// moments; one that keeps them waits out `SLOW_RETRY_DELAY` before it tries
/// again, and throws nothing away for several of those.
async fn assert_jobs_keep_waiting<T>(sender: &async_channel::Sender<T>, waiting: usize) {
    let start = std::time::Instant::now();
    while sender.len() > waiting {
        assert!(
            start.elapsed() < WAIT,
            "the writer should have taken the first job by now"
        );
        task::sleep(Duration::from_millis(5)).await;
    }
    let start = std::time::Instant::now();
    while start.elapsed() < SLOW_RETRY_DELAY / 2 {
        assert_eq!(
            sender.len(),
            waiting,
            "the queued jobs should still be waiting while the database takes no writes"
        );
        task::sleep(Duration::from_millis(5)).await;
    }
}

/// After a failover the database that is left takes no writes: "cannot execute
/// INSERT in a read-only transaction". That is not a problem with the job, so
/// the jobs are kept until a database that takes them is back, as long as that
/// is within about `DISCARD_BACKLOG_AFTER_ATTEMPTS` retry delays. After that
/// they are thrown away; this test lets the database take writes again well
/// before.
///
/// The test stages the failure with a trigger that reports what PostgreSQL
/// reports, SQLSTATE and all. A role with default_transaction_read_only on
/// would be closer to the real thing, but then the migrations already fail
/// when the connection is opened and the writer never gets to a job.
#[async_std::test]
async fn test_a_read_only_database_does_not_drop_every_job() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    let after_pool = unique_name("pool");
    let trigger = RefusingTrigger::install(
        &mut conn,
        &pool,
        "cannot execute INSERT in a read-only transaction",
        "25006",
    );

    let (sender, receiver) = async_channel::unbounded();
    for _ in 0..3 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    let url = db_url.clone();
    task::spawn(async move { db_writer_task(receiver, &url, SLOW_RETRY_DELAY).await });

    // One job is held back for the next connection, the other two wait in the
    // channel. None of them is dropped just because the database would not
    // take the first one.
    assert_jobs_keep_waiting(&sender, 2).await;
    assert!(
        rows_of_pool(&mut conn, &pool).is_empty(),
        "nothing can be written while the database takes no writes"
    );

    // The database takes writes again.
    trigger.remove(&mut conn);
    sender.send(real_block_job(&after_pool)).await.unwrap();

    let rows = wait_for_rows(&mut conn, &pool, 3).await;
    assert_eq!(
        rows.len(),
        3,
        "every job that waited should be written once the database takes writes again"
    );
    wait_for_rows(&mut conn, &after_pool, 1).await;
}

/// The same database URL with another role as the user.
fn url_with_user(db_url: &str, user: &str) -> String {
    let (scheme, rest) = db_url
        .split_once("://")
        .expect("the database URL should name a scheme");
    let host = match rest.split_once('@') {
        Some((_, host)) => host,
        None => rest,
    };
    format!("{}://{}@{}", scheme, user, host)
}

/// A role of its own for one test, so a privilege taken away from it does not
/// touch the connections of the tests running next to it. It may do what the
/// role of the tool does: write the jobs and run the migrations.
struct TestRole {
    name: String,
}

impl TestRole {
    fn create(conn: &mut PgConnection) -> TestRole {
        let name = unique_name("role").replace('-', "_");
        for statement in [
            format!("CREATE ROLE {name} LOGIN"),
            format!("GRANT ALL ON SCHEMA public TO {name}"),
            format!("GRANT ALL ON ALL TABLES IN SCHEMA public TO {name}"),
            format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO {name}"),
        ] {
            change_table(conn, &statement)
                .unwrap_or_else(|e| panic!("'{}' should work: {}", statement, e));
        }
        TestRole { name }
    }

    fn remove(self, conn: &mut PgConnection) {
        for statement in [
            format!(
                "REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM {}",
                self.name
            ),
            format!(
                "REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {}",
                self.name
            ),
            format!("REVOKE ALL ON SCHEMA public FROM {}", self.name),
            format!("DROP ROLE {}", self.name),
        ] {
            let _ = change_table(conn, &statement);
        }
    }
}

/// Not being allowed to write is not a problem with the job either: the tool
/// used to drop every single job for as long as the permission was gone, while
/// the operator saw one line in the log per job and nothing else. The jobs are
/// kept and written once writing is allowed again, as long as that is within
/// about `DISCARD_BACKLOG_AFTER_ATTEMPTS` retry delays; after that they are
/// thrown away like the jobs waiting for a database that cannot be reached.
#[async_std::test]
async fn test_a_revoked_permission_does_not_drop_every_job() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let role = TestRole::create(&mut conn);
    let pool = unique_name("pool");
    let after_pool = unique_name("pool");
    change_table(
        &mut conn,
        &format!("REVOKE INSERT ON job_updates FROM {}", role.name),
    )
    .expect("taking the insert permission away should work");

    let (sender, receiver) = async_channel::unbounded();
    for _ in 0..3 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    let url = url_with_user(&db_url, &role.name);
    task::spawn(async move { db_writer_task(receiver, &url, SLOW_RETRY_DELAY).await });

    // Opening the connection and running the migrations still works, only the
    // job cannot be written. The jobs are kept all the same.
    assert_jobs_keep_waiting(&sender, 2).await;
    assert!(
        rows_of_pool(&mut conn, &pool).is_empty(),
        "nothing can be written while writing is not allowed"
    );

    // Writing is allowed again.
    change_table(
        &mut conn,
        &format!("GRANT INSERT ON job_updates TO {}", role.name),
    )
    .expect("giving the insert permission back should work");
    sender.send(real_block_job(&after_pool)).await.unwrap();

    let rows = wait_for_rows(&mut conn, &pool, 3).await;
    assert_eq!(
        rows.len(),
        3,
        "every job that waited should be written once writing is allowed again"
    );
    wait_for_rows(&mut conn, &after_pool, 1).await;

    role.remove(&mut conn);
}

/// Cuts the connections of everything that calls itself by the given
/// application name, the way a restart of the database or a firewall does.
/// Returns how many connections were cut.
fn terminate_connections(conn: &mut PgConnection, application_name: &str) -> usize {
    #[derive(diesel::QueryableByName)]
    struct Terminated {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Bool>)]
        terminated: Option<bool>,
    }

    diesel::sql_query(format!(
        "SELECT pg_terminate_backend(pid) AS terminated FROM pg_stat_activity \
         WHERE pid <> pg_backend_pid() AND datname = current_database() \
         AND application_name = '{}'",
        application_name
    ))
    .load::<Terminated>(conn)
    .expect("cutting the connections should work")
    .iter()
    .filter(|row| row.terminated == Some(true))
    .count()
}

/// A connection to the database can be cut while the tool runs: the database
/// is restarted, or something in between drops the connection. The writer has
/// to open a new one, instead of giving up on every job from then on.
#[async_std::test]
async fn test_the_writer_reconnects_after_the_connection_was_cut() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    // The writer says who it is on its connection, so this test only cuts its
    // own connection and leaves the tests running next to it alone.
    let application_name = unique_name("writer").replace('-', "_");
    let writer_url = format!("{}?application_name={}", db_url, application_name);

    let (sender, receiver) = async_channel::unbounded();
    sender.send(real_block_job(&pool)).await.unwrap();
    task::spawn(async move { db_writer_task(receiver, &writer_url, RETRY_DELAY).await });
    wait_for_rows(&mut conn, &pool, 1).await;

    assert_eq!(
        terminate_connections(&mut conn, &application_name),
        1,
        "the connection of the writer should have been cut"
    );

    // The jobs sent after the cut are written once the writer has reconnected.
    // The first of them runs into the connection that is gone and is kept for
    // the new one, so none of them is lost.
    sender.send(real_block_job(&pool)).await.unwrap();
    sender.send(real_block_job(&pool)).await.unwrap();

    let rows = wait_for_rows(&mut conn, &pool, 3).await;
    assert_eq!(
        rows.len(),
        3,
        "the jobs sent after the cut should be in the database"
    );
}

/// Cuts the connection of whoever writes a job of the given pool, for the
/// first few of those jobs. A sequence counts the writes, because it keeps
/// counting even though the insert that was cut never finishes.
struct ConnectionCutter {
    name: String,
}

impl ConnectionCutter {
    fn install(conn: &mut PgConnection, pool_name: &str, cuts: i64) -> ConnectionCutter {
        let name = unique_name("cut").replace('-', "_");
        change_table(conn, &format!("CREATE SEQUENCE {name}_seq"))
            .expect("creating the sequence should work");
        change_table(
            conn,
            &format!(
                "CREATE FUNCTION {name}() RETURNS trigger AS $$ BEGIN \
                 IF NEW.pool = '{pool_name}' THEN \
                 IF nextval('{name}_seq') <= {cuts} THEN \
                 PERFORM pg_terminate_backend(pg_backend_pid()); \
                 END IF; END IF; RETURN NEW; END; $$ LANGUAGE plpgsql"
            ),
        )
        .expect("creating the trigger function should work");
        change_table(
            conn,
            &format!(
                "CREATE TRIGGER {name} BEFORE INSERT ON job_updates \
                 FOR EACH ROW EXECUTE FUNCTION {name}()"
            ),
        )
        .expect("creating the trigger should work");
        ConnectionCutter { name }
    }

    fn remove(self, conn: &mut PgConnection) {
        let _ = change_table(conn, &format!("DROP TRIGGER {} ON job_updates", self.name));
        let _ = change_table(conn, &format!("DROP FUNCTION {}()", self.name));
        let _ = change_table(conn, &format!("DROP SEQUENCE {}_seq", self.name));
    }
}

/// A connection that breaks while a job is on its way into the database used
/// to cost that job: it was out of the channel already and never written. The
/// writer keeps it instead and writes it on the next connection.
#[async_std::test]
async fn test_the_job_in_flight_is_written_after_a_reconnect() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    // The first write of this pool cuts the connection, the one after it works.
    let cutter = ConnectionCutter::install(&mut conn, &pool, 1);

    let job = real_block_job(&pool);
    let (sender, receiver) = async_channel::unbounded();
    sender.send(job.clone()).await.unwrap();
    let url = db_url.clone();
    task::spawn(async move { db_writer_task(receiver, &url, RETRY_DELAY).await });

    let rows = wait_for_rows(&mut conn, &pool, 1).await;
    assert_eq!(
        rows.len(),
        1,
        "the job that was in flight should be in the database"
    );
    assert_row_matches_job(&rows[0], &job);

    cutter.remove(&mut conn);
}

/// A job that is kept for the next connection must not be kept forever. If
/// something lets the connection and the migrations through but breaks the
/// connection on every insert of that job, a proxy in between for example,
/// every failed attempt still counts. Once there are enough of them, the job
/// is thrown away with the ones waiting behind it, and the jobs that come after
/// that are written. Counting the attempts from one again after each insert
/// would keep the writer on that one job forever, with nothing behind it
/// written and the channel growing without bounds.
#[async_std::test]
async fn test_failures_while_writing_reach_the_discard_threshold() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    let after_pool = unique_name("pool");
    // Every write of this pool cuts the connection, so the connection and the
    // migrations always work and the insert never does.
    let cutter = ConnectionCutter::install(&mut conn, &pool, i64::MAX);
    let retry_delay = Duration::from_millis(100);

    let (sender, receiver) = async_channel::unbounded();
    for _ in 0..4 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    let url = db_url.clone();
    task::spawn(async move { db_writer_task(receiver, &url, retry_delay).await });

    // The count reaches the threshold and the jobs are given up on, the one
    // that was tried again and again as well as the ones waiting behind it.
    let start = std::time::Instant::now();
    while !sender.is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the {} jobs should have been thrown away after {} attempts that failed while writing",
            sender.len(),
            DISCARD_BACKLOG_AFTER_ATTEMPTS,
        );
        task::sleep(Duration::from_millis(20)).await;
    }

    // The writer waits out the delay before its next attempt now. A job sent
    // in that time is not stuck behind the one that never goes in.
    task::sleep(retry_delay / 2).await;
    sender.send(real_block_job(&after_pool)).await.unwrap();
    wait_for_rows(&mut conn, &after_pool, 1).await;
    assert!(
        rows_of_pool(&mut conn, &pool).is_empty(),
        "no job that breaks the connection should be in the database"
    );

    cutter.remove(&mut conn);
}

/// A writer that still holds a job nobody can write stops once nobody sends
/// jobs anymore: it gives up on that job after the usual number of attempts
/// instead of trying it forever.
#[async_std::test]
async fn test_a_writer_holding_a_job_that_never_goes_in_stops() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    // Every write of this pool cuts the connection.
    let cutter = ConnectionCutter::install(&mut conn, &pool, i64::MAX);

    let (sender, receiver) = async_channel::unbounded();
    sender.send(real_block_job(&pool)).await.unwrap();
    let url = db_url.clone();
    let writer = task::spawn(async move { db_writer_task(receiver, &url, RETRY_DELAY).await });

    // Once the writer has taken the job out of the channel, nobody sends jobs
    // anymore, for example because the main task stopped.
    let start = std::time::Instant::now();
    while !sender.is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the writer should have taken the job"
        );
        task::sleep(Duration::from_millis(5)).await;
    }
    drop(sender);

    timeout(WAIT, writer)
        .await
        .expect("the writer should stop once it has given up on the job it holds");

    cutter.remove(&mut conn);
}

/// The jobs waiting for a database that cannot be reached are thrown away at
/// some point: the channel they sit in has no bound and would grow until the
/// tool runs out of memory. As long as the database may just be restarting,
/// they are kept.
#[async_std::test]
async fn test_the_backlog_is_thrown_away_only_after_repeated_failures() {
    // Port 1 is not open, so the writer cannot reach a database at all. No
    // test database is needed for this.
    let db_url = "postgres://127.0.0.1:1/nothing".to_string();
    let retry_delay = Duration::from_millis(100);
    // The writer tries right away and then once more per delay, so the attempt
    // that throws the backlog away is this long after it started. Both bounds
    // below are counted from there, so the test pins the threshold instead of
    // waiting out a budget that any number of attempts fits into.
    let until_discard = retry_delay * (DISCARD_BACKLOG_AFTER_ATTEMPTS - 1);

    let (sender, receiver) = async_channel::unbounded();
    for _ in 0..3 {
        sender
            .send(real_block_job(&unique_name("pool")))
            .await
            .unwrap();
    }
    let started = std::time::Instant::now();
    task::spawn(async move { db_writer_task(receiver, &db_url, retry_delay).await });

    // Shortly before that attempt the jobs are all still there: the database
    // may well be back for the next one. The writer waits out the delay
    // between two attempts, so it cannot be further along than this.
    task::sleep(until_discard - retry_delay / 2).await;
    assert_eq!(
        sender.len(),
        3,
        "the jobs should still be waiting until {} attempts have failed",
        DISCARD_BACKLOG_AFTER_ATTEMPTS
    );

    // Once that attempt has failed too the jobs are given up on, and not much
    // later: the channel has no bound and would grow until the tool runs out
    // of memory.
    let deadline = until_discard + Duration::from_secs(2);
    while !sender.is_empty() {
        assert!(
            started.elapsed() < deadline,
            "the {} jobs should have been thrown away {:?} after the start, once {} attempts had failed",
            sender.len(),
            deadline,
            DISCARD_BACKLOG_AFTER_ATTEMPTS,
        );
        task::sleep(Duration::from_millis(10)).await;
    }
}

/// Nothing has gone wrong when the writer starts, so the first job is written
/// right away instead of waiting out the delay between two attempts.
#[async_std::test]
async fn test_the_first_job_does_not_wait_for_the_retry_delay() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");

    // A delay so long that a writer waiting for it would make this test fail.
    let retry_delay = Duration::from_secs(300);
    let (sender, receiver) = async_channel::unbounded();
    sender.send(real_block_job(&pool)).await.unwrap();
    let url = db_url.clone();
    task::spawn(async move { db_writer_task(receiver, &url, retry_delay).await });

    let start = std::time::Instant::now();
    while rows_of_pool(&mut conn, &pool).is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the first job should be written without waiting for the retry delay"
        );
        task::sleep(Duration::from_millis(20)).await;
    }
}

/// The same database URL with another database name.
fn url_with_database(db_url: &str, database: &str) -> String {
    let (before, _) = db_url
        .rsplit_once('/')
        .expect("the database URL should name a database");
    format!("{}/{}", before, database)
}

/// Two instances of the tool started together both run the migrations against
/// a database that has none of the tables yet. Without a lock around the run
/// they create the same tables at the same time and all but one of them fail.
#[async_std::test]
async fn test_migrations_running_next_to_each_other_all_work() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    // A database of its own, because the one the other tests share has its
    // tables already and the migrations would have nothing to do.
    let fresh = unique_name("fresh").replace('-', "_");
    diesel::sql_query(format!("CREATE DATABASE {fresh}"))
        .execute(&mut conn)
        .expect("creating a database for this test should work");
    let fresh_url = url_with_database(&db_url, &fresh);

    // More than two, because two of them may well take their turns by chance.
    const INSTANCES: usize = 6;
    let (done_sender, done_receiver) = std::sync::mpsc::channel();
    for _ in 0..INSTANCES {
        let url = fresh_url.clone();
        let done = done_sender.clone();
        // Plain threads, so all of them really are in the migrations at once.
        std::thread::spawn(move || {
            let _ = done.send(connect_and_migrate(&url).is_some());
        });
    }
    drop(done_sender);

    for instance in 0..INSTANCES {
        let migrated = done_receiver
            .recv_timeout(WAIT)
            .unwrap_or_else(|e| panic!("instance {} should be done by now: {}", instance, e));
        assert!(
            migrated,
            "the migrations of instance {} should have worked",
            instance
        );
    }

    let _ = diesel::sql_query(format!("DROP DATABASE {fresh}")).execute(&mut conn);
}

/// An instance that holds the lock of the migrations and never lets go of it,
/// because it is stuck or because its connection hangs, must not keep the
/// other instances waiting for it without a word. They give up after a while
/// with an error, which the writer logs before it tries again later, and the
/// first attempt after the lock is free works.
#[async_std::test]
async fn test_waiting_for_the_migration_lock_gives_up() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    // A database of its own, because an advisory lock belongs to one database:
    // holding it here leaves the writers of the other tests alone.
    let fresh = unique_name("locked").replace('-', "_");
    diesel::sql_query(format!("CREATE DATABASE {fresh}"))
        .execute(&mut conn)
        .expect("creating a database for this test should work");
    let fresh_url = url_with_database(&db_url, &fresh);

    let mut holder =
        PgConnection::establish(&fresh_url).expect("the fresh database should be reachable");
    diesel::sql_query("SELECT pg_advisory_lock($1)")
        .bind::<diesel::sql_types::BigInt, _>(MIGRATION_LOCK_KEY)
        .execute(&mut holder)
        .expect("taking the lock of the migrations should work");

    let (done_sender, done_receiver) = std::sync::mpsc::channel();
    let url = fresh_url.clone();
    std::thread::spawn(move || {
        let _ = done_sender.send(connect_and_migrate(&url).is_some());
    });
    let migrated = done_receiver
        .recv_timeout(MIGRATION_LOCK_TIMEOUT + WAIT)
        .expect("waiting for the lock of the migrations should give up at some point");
    assert!(
        !migrated,
        "the migrations should not have run while another instance held the lock"
    );

    drop(holder);
    assert!(
        connect_and_migrate(&fresh_url).is_some(),
        "the migrations should run once the lock is free"
    );

    let _ = diesel::sql_query(format!("DROP DATABASE {fresh}")).execute(&mut conn);
}

#[async_std::test]
async fn test_closed_job_channel_stops_the_writer() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");

    let (sender, receiver) = async_channel::unbounded();
    sender.send(real_block_job(&pool)).await.unwrap();
    // Nobody sends jobs anymore, for example because the main task stopped.
    drop(sender);

    // The writer runs in this test rather than in a task of its own, so a
    // panic in the writer fails the test.
    timeout(WAIT, db_writer_task(receiver, &db_url, RETRY_DELAY))
        .await
        .expect("the writer should stop once nobody sends jobs anymore");

    assert_eq!(
        rows_of_pool(&mut conn, &pool).len(),
        1,
        "the job that was still queued should have been written before the writer stopped"
    );
}

/// Waits until a log line of the given writer holds the given text.
async fn wait_for_log_line(writer: task::TaskId, text: &str) {
    let start = std::time::Instant::now();
    while log_lines_with(writer, text).is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "no log line of the writer said '{}' within {:?}",
            text,
            WAIT
        );
        task::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until the writer has taken every job out of the channel.
async fn wait_for_empty_channel<T>(sender: &async_channel::Sender<T>) {
    let start = std::time::Instant::now();
    while !sender.is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the {} jobs in the channel should have been thrown away within {:?}",
            sender.len(),
            WAIT
        );
        task::sleep(Duration::from_millis(20)).await;
    }
}

/// The jobs that are thrown away are counted, and the count is the whole loss
/// since the writer started: the job that was on its way into the database
/// when it broke is thrown away with the ones waiting behind it, and a second
/// round of jobs adds to the first. A count that started over with every round
/// would tell an operator far less was lost than really was.
#[async_std::test]
async fn test_the_jobs_thrown_away_add_up_over_several_rounds() {
    let db_url = match test_database_url() {
        Some(url) => url,
        None => return,
    };
    collect_log_lines();
    let mut conn = connect(&db_url);
    let pool = unique_name("pool");
    // Every write of this pool cuts the connection, so the connection and the
    // migrations always work and no job of it ever reaches the database.
    let cutter = ConnectionCutter::install(&mut conn, &pool, i64::MAX);
    let retry_delay = Duration::from_millis(100);

    // Both jobs are queued before the writer starts: the first is the one in
    // flight when the connection breaks, the second waits in the channel.
    let (sender, receiver) = async_channel::unbounded();
    for _ in 0..2 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    let url = db_url.clone();
    let writer = task::spawn(async move { db_writer_task(receiver, &url, retry_delay).await })
        .task()
        .id();

    wait_for_empty_channel(&sender).await;
    wait_for_log_line(writer, "(jobs thrown away so far: 2)").await;

    // Three more jobs go the same way, and the count carries on from two
    // instead of starting over.
    for _ in 0..3 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    wait_for_empty_channel(&sender).await;
    wait_for_log_line(writer, "(jobs thrown away so far: 5)").await;

    cutter.remove(&mut conn);
}

/// A database that has been gone for a while has had the jobs that were
/// waiting for it thrown away already, so there is nothing left to throw away
/// on the attempts after that. The writer says nothing about jobs then: an
/// operator who read that it threw jobs away would go looking for a loss that
/// never happened.
#[async_std::test]
async fn test_no_jobs_are_claimed_thrown_away_when_none_were_waiting() {
    // Port 1 is not open, so the writer cannot reach a database at all. No
    // test database is needed for this.
    let db_url = "postgres://127.0.0.1:1/nothing".to_string();
    collect_log_lines();
    let retry_delay = Duration::from_millis(100);

    let (sender, receiver) = async_channel::unbounded();
    sender
        .send(real_block_job(&unique_name("pool")))
        .await
        .unwrap();
    let url = db_url.clone();
    let writer = task::spawn(async move { db_writer_task(receiver, &url, retry_delay).await })
        .task()
        .id();

    // The one job that was waiting is thrown away, so the writer has reached
    // the attempt after which it looks at the backlog on every attempt.
    wait_for_empty_channel(&sender).await;
    wait_for_log_line(writer, "threw away the 1 jobs").await;
    // From here on nothing is waiting for it, on this and on many more
    // attempts.
    task::sleep(retry_delay * (DISCARD_BACKLOG_AFTER_ATTEMPTS + 5)).await;

    let claimed = log_lines_with(writer, "threw away");
    assert_eq!(
        claimed.len(),
        1,
        "the writer should say it threw jobs away only when some were waiting: {:?}",
        claimed
    );
    drop(sender);
}
