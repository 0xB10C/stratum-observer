use crate::schema::job_updates;
use crate::types::JobUpdate;
use crate::types::NewJobUpdate;
use async_channel::Receiver;
use async_std::task;
use diesel::pg::PgConnection;
use diesel::prelude::*;
use diesel::result::{DatabaseErrorKind, Error as DieselError};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use log::{debug, error, info};
use std::time::Duration;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations/");

/// How long to wait before trying to reach the database again.
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(3);

/// After this many failed attempts to reach the database, the jobs waiting in
/// the channel are thrown away. The database has been gone for a while by
/// then and the channel would otherwise grow without bounds.
pub const DISCARD_BACKLOG_AFTER_ATTEMPTS: u32 = 5;

/// Tells whether the error means the connection to the database is gone. A new
/// connection can fix that, while all other errors are about the row itself.
fn is_connection_error(e: &DieselError) -> bool {
    matches!(
        e,
        DieselError::DatabaseError(DatabaseErrorKind::ClosedConnection, _)
            | DieselError::DatabaseError(DatabaseErrorKind::UnableToSendCommand, _)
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

/// Opens a connection to the database and brings its tables up to date. Says
/// what went wrong to the log and hands back nothing when either of the two
/// does not work: both mean we have no database to write to for now.
fn connect_and_migrate(db_url: &str) -> Option<PgConnection> {
    let mut conn = match PgConnection::establish(db_url) {
        Ok(conn) => conn,
        Err(e) => {
            error!("Could not connect to database: {}", e);
            return None;
        }
    };
    match conn.run_pending_migrations(MIGRATIONS) {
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
    // The job the database did not take because the connection broke under it.
    // It is kept here and written on the next connection, so a connection that
    // comes and goes costs no job, but may store this one twice: an insert that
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
            // A job that was in flight when the last connection broke is
            // written first, before anything new is taken from the channel.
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
                if is_connection_error(&e) {
                    error!("Lost the connection to the database while inserting a job, keeping the job for the next connection: {}", e);
                    in_flight = Some(job);
                    // One more failed attempt, on top of the ones before it.
                    // Starting the count over here would keep it from ever
                    // reaching the number of attempts after which the backlog
                    // is thrown away, as long as it is the writing that fails
                    // and not the connecting: a job that breaks the connection
                    // every time would be tried forever, and nothing behind
                    // it would be written.
                    failed_attempts = failed_attempts.saturating_add(1);
                    break;
                }
                // Something is wrong with this job, so it is the only one we
                // give up on. The jobs waiting behind it are still fine.
                dropped_jobs += 1;
                error!("The database refused the job of pool '{}' from {}, dropping it: {} (jobs dropped so far: {})", job.pool, job.timestamp, e, dropped_jobs);
                continue;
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
    /// reported. The message is the one a terminated connection gives.
    fn database_error(kind: DatabaseErrorKind) -> DieselError {
        DieselError::DatabaseError(
            kind,
            Box::new("server closed the connection unexpectedly".to_string()),
        )
    }

    /// Only a connection that is gone is worth opening again. Mistaking a row
    /// the database refuses for a lost connection would mean reconnecting over
    /// and over, and taking a lost connection for a bad row would mean
    /// throwing away every job from then on.
    #[test]
    fn a_lost_connection_is_told_apart_from_a_refused_row() {
        assert!(is_connection_error(&database_error(
            DatabaseErrorKind::ClosedConnection
        )));
        assert!(is_connection_error(&database_error(
            DatabaseErrorKind::UnableToSendCommand
        )));

        assert!(!is_connection_error(&database_error(
            DatabaseErrorKind::UniqueViolation
        )));
        assert!(!is_connection_error(&database_error(
            DatabaseErrorKind::NotNullViolation
        )));
        assert!(!is_connection_error(&database_error(
            DatabaseErrorKind::Unknown
        )));
        assert!(!is_connection_error(&DieselError::NotFound));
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
