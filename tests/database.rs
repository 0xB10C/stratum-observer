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
    task::spawn(async move { db_writer_task(receiver, &url, RETRY_DELAY).await });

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

    constraint.remove(&mut conn);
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

    // The job that is on its way when the connection is cut goes down with it.
    // The ones after it are written once the writer has reconnected.
    sender.send(real_block_job(&pool)).await.unwrap();
    sender.send(real_block_job(&pool)).await.unwrap();

    let rows = wait_for_rows(&mut conn, &pool, 2).await;
    assert_eq!(
        rows.len(),
        2,
        "the job sent after the cut should be in the database"
    );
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
