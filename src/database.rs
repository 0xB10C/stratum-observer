use crate::schema::job_updates;
use crate::types::JobUpdate;
use crate::types::NewJobUpdate;
use async_channel::Receiver;
use async_std::task;
use diesel::pg::PgConnection;
use diesel::prelude::*;
use diesel::result::{DatabaseErrorKind, Error as DieselError};
use diesel::sql_types::BigInt;
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use log::{debug, error, info};
use std::time::Duration;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations/");

/// How long to wait before trying to reach the database again.
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(3);

/// After this many failed attempts in a row to reach the database or to write
/// a job into it, the jobs waiting in the channel are thrown away. The
/// database has been gone, or has taken no job, for a while by then and the
/// channel would otherwise grow without bounds.
pub const DISCARD_BACKLOG_AFTER_ATTEMPTS: u32 = 5;

/// Tells whether the database refused this one job, rather than being unable
/// to take any job at all.
///
/// Only a few errors are about the job itself: the row is already there, it
/// holds a null where the table wants a value, it does not pass a check, or it
/// points at something that is not there. One of its values not even being
/// something we can send belongs here too, the job never reached the database
/// then. Dropping that one job and carrying on is right, the jobs around it
/// are fine and have no reason to fail with it.
///
/// Everything else is taken to mean that the database or its schema cannot be
/// written right now: no permission to write, a read only transaction after a
/// failover to a standby, a table or a column that is not there, a disk that
/// is full. Dropping jobs does not help with any of those, so the job is kept
/// and tried again on a new connection after a wait. That loses nothing when
/// the trouble is over within about `DISCARD_BACKLOG_AFTER_ATTEMPTS` waits.
/// After that the job and the ones waiting behind it are thrown away, the same
/// as for a database that cannot be reached.
///
/// diesel has a name for only a few of the errors PostgreSQL reports. It calls
/// all others `Unknown` and does not hand on the code PostgreSQL gave them, so
/// a missing permission, a full disk, the error of a trigger, an exclusion
/// constraint and a value of one row that the database does not take all look
/// the same here. Such an error about one row is tried again like the others,
/// and once the attempts run out it takes the jobs waiting behind it with it,
/// where dropping it would have cost only that one job.
fn only_this_job_is_refused(e: &DieselError) -> bool {
    matches!(
        e,
        DieselError::DatabaseError(
            DatabaseErrorKind::UniqueViolation
                | DatabaseErrorKind::NotNullViolation
                | DatabaseErrorKind::CheckViolation
                | DatabaseErrorKind::ForeignKeyViolation,
            _,
        ) | DieselError::SerializationError(_)
    )
}

/// Throws away everything that waits in the channel and says how much that
/// was.
async fn discard_backlog<T>(receiver: &Receiver<T>) -> u32 {
    let mut discarded = 0;
    while !receiver.is_empty() {
        discarded += 1;
        let _ = receiver.recv().await;
    }
    discarded
}

/// The advisory lock the migrations are run under. Every instance of this tool
/// has to pick the same number, and everything else that takes advisory locks
/// in the same database should not pick it by chance: these bytes spell out
/// "STRATUM".
pub const MIGRATION_LOCK_KEY: i64 = 0x0053_5452_4154_554d;

/// How long an instance waits for another one to finish its migrations. It
/// gives up after that, says so in the log and tries again later, the same as
/// when it cannot reach the database, instead of waiting without a word for as
/// long as the other one is stuck. The wait blocks the thread the writer runs
/// on, one more reason to keep it short. It holds for every other lock the
/// migrations wait for, too.
pub const MIGRATION_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Brings the tables up to date, taking turns with other instances of this
/// tool. Two instances that start together would otherwise run the migrations
/// together, and creating the same table twice at the same time fails for one
/// of them. Under the lock the one that comes second finds there is nothing
/// left to do.
///
/// The lock, the migrations and the bookkeeping table diesel creates for them
/// all happen in one transaction, and the lock is given back when it ends,
/// whether the migrations worked or not. A connection pooler that hands out
/// a server connection per transaction runs all of it on the same one, so no
/// lock is left behind on a connection that somebody else gets next. Each
/// migration still runs in a transaction of its own, which becomes a
/// savepoint in this one.
fn migrate(conn: &mut PgConnection) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    conn.transaction(|conn| {
        // SET does not take parameters, so the number goes into the statement.
        diesel::sql_query(format!(
            "SET LOCAL lock_timeout = {}",
            MIGRATION_LOCK_TIMEOUT.as_millis()
        ))
        .execute(conn)?;
        diesel::sql_query("SELECT pg_advisory_xact_lock($1)")
            .bind::<BigInt, _>(MIGRATION_LOCK_KEY)
            .execute(conn)?;
        conn.run_pending_migrations(MIGRATIONS)?;
        Ok(())
    })
}

/// Opens a connection to the database and brings its tables up to date. Says
/// what went wrong to the log and hands back nothing when the connection
/// cannot be opened or the migrations do not work, which includes waiting too
/// long for the lock they run under: all of that means we have no database to
/// write to for now.
pub fn connect_and_migrate(db_url: &str) -> Option<PgConnection> {
    let mut conn = match PgConnection::establish(db_url) {
        Ok(conn) => conn,
        Err(e) => {
            error!("Could not connect to database: {}", e);
            return None;
        }
    };
    match migrate(&mut conn) {
        Ok(_) => debug!("Ran database migrations"),
        Err(e) => {
            error!("Could not run database migrations: {}", e);
            return None;
        }
    }
    Some(conn)
}

pub async fn db_writer_task(
    receiver: Receiver<JobUpdate<'_>>,
    db_url: &str,
    retry_delay: Duration,
) {
    info!("Started database writer task with database at {}", db_url);
    let mut failed_attempts: u32 = 0;
    // The job the database did not take, for any reason other than one about
    // the row itself. It is kept here and written on the next connection, so a
    // connection that comes and goes, or a database that cannot be written for
    // a short while, costs no job. It may store this one twice: an insert that
    // went through just before the connection broke is written again, and
    // nothing in the table tells the two rows apart.
    let mut in_flight: Option<NewJobUpdate> = None;
    // How many jobs this task has lost since it started, so the loss shows up
    // as a number an operator can read instead of only as a flood of lines.
    let mut dropped_jobs: u64 = 0;
    let mut thrown_away_jobs: u64 = 0;
    loop {
        if failed_attempts > 0 {
            if failed_attempts >= DISCARD_BACKLOG_AFTER_ATTEMPTS {
                let mut discarded_jobs = discard_backlog(&receiver).await;
                if in_flight.take().is_some() {
                    // The database has not taken a job for a while now, so
                    // the job kept for the next try goes the same way as the
                    // ones waiting behind it. Holding on to it forever would
                    // mean never getting to the jobs that come after it.
                    discarded_jobs += 1;
                }
                if discarded_jobs > 0 {
                    thrown_away_jobs += u64::from(discarded_jobs);
                    error!("The database has not taken a job for {} attempts, threw away the {} jobs waiting for it (jobs thrown away so far: {})", failed_attempts, discarded_jobs, thrown_away_jobs);
                } else {
                    debug!("The database has not taken a job for {} attempts, no jobs are waiting for it", failed_attempts);
                }
            }
            task::sleep(retry_delay).await;
        }

        if receiver.is_closed() && receiver.is_empty() && in_flight.is_none() {
            info!("Nobody sends jobs to the database anymore, stopping");
            return;
        }

        let mut conn = match connect_and_migrate(db_url) {
            Some(conn) => conn,
            None => {
                failed_attempts = failed_attempts.saturating_add(1);
                continue;
            }
        };

        loop {
            // A job the last connection did not take is written first,
            // before anything new is taken from the channel.
            let job = match in_flight.take() {
                Some(job) => job,
                None => match receiver.recv().await {
                    Ok(update) => NewJobUpdate::from(update),
                    Err(e) => {
                        info!("Stopped writing jobs to the database: {}", e);
                        return;
                    }
                },
            };

            if let Err(e) = diesel::insert_into(job_updates::table)
                .values(&job)
                .execute(&mut conn)
            {
                if only_this_job_is_refused(&e) {
                    // Something is wrong with this job, so it is the only one
                    // we give up on. The jobs waiting behind it are still fine.
                    dropped_jobs += 1;
                    error!("The database refused the job of pool '{}' from {}, dropping it: {} (jobs dropped so far: {})", job.pool, job.timestamp, e, dropped_jobs);
                    continue;
                }
                // The database cannot be written at the moment. Keep the job
                // and try it again on a new connection after the delay. The
                // migrations run on that connection too, but they only add
                // what they have not added before: a table that was dropped
                // by hand stays missing.
                error!("Could not write the job of pool '{}' from {} to the database, keeping it for the next connection: {}", job.pool, job.timestamp, e);
                in_flight = Some(job);
                // One more failed attempt, on top of the ones before it.
                // Starting the count over here would keep it from ever
                // reaching the number of attempts after which the backlog is
                // thrown away, as long as it is the writing that fails and not
                // the connecting: the job would be tried forever, and nothing
                // behind it would be written.
                failed_attempts = failed_attempts.saturating_add(1);
                break;
            }

            // A job went into the database, so whatever failed before it is
            // over and the next failure starts counting from the beginning.
            failed_attempts = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error of the given kind, the way diesel hands on what PostgreSQL
    /// reported. Only the kind is looked at, so the message is always the
    /// same.
    fn database_error(kind: DatabaseErrorKind) -> DieselError {
        DieselError::DatabaseError(kind, Box::new("the database said no".to_string()))
    }

    /// Only the job the database picked out is dropped, and the kind of error
    /// diesel hands on is all that tells it apart. Taking a database that
    /// cannot be written for a bad job would mean dropping every job from then
    /// on, and taking a bad job for a database that cannot be written would
    /// mean opening connections over and over.
    #[test]
    fn a_refused_job_is_told_apart_from_a_database_that_cannot_be_written() {
        for kind in [
            DatabaseErrorKind::UniqueViolation,
            DatabaseErrorKind::NotNullViolation,
            DatabaseErrorKind::CheckViolation,
            DatabaseErrorKind::ForeignKeyViolation,
        ] {
            assert!(
                only_this_job_is_refused(&database_error(kind)),
                "{:?} is about the one job",
                kind
            );
        }
        assert!(
            only_this_job_is_refused(&DieselError::SerializationError(Box::new(std::fmt::Error))),
            "a value that cannot be sent is about the one job"
        );

        for kind in [
            DatabaseErrorKind::ClosedConnection,
            DatabaseErrorKind::UnableToSendCommand,
            DatabaseErrorKind::ReadOnlyTransaction,
            DatabaseErrorKind::SerializationFailure,
        ] {
            assert!(
                !only_this_job_is_refused(&database_error(kind)),
                "{:?} says the database cannot be written",
                kind
            );
        }
        // diesel calls every error it has no name for `Unknown`, whatever it
        // is about: a permission or a table that is missing, a full disk, but
        // also an error that only one row runs into. Nothing here can tell
        // those apart, and all of them count as the database not taking
        // writes.
        assert!(
            !only_this_job_is_refused(&database_error(DatabaseErrorKind::Unknown)),
            "an error diesel has no name for counts as the database not taking writes"
        );
        assert!(!only_this_job_is_refused(&DieselError::NotFound));
    }

    #[async_std::test]
    async fn throwing_away_the_backlog_empties_the_channel() {
        let (sender, receiver) = async_channel::unbounded();
        for job in 0..3 {
            sender.send(job).await.expect("the channel takes the job");
        }

        assert_eq!(discard_backlog(&receiver).await, 3);
        assert!(receiver.is_empty(), "nothing should be left in the channel");
        // Nothing waiting is nothing to throw away.
        assert_eq!(discard_backlog(&receiver).await, 0);
    }
}
