use async_channel::unbounded;
use async_std::future;
use async_std::task;
use env_logger::Env;
use log::{debug, error, info, warn};
use std::collections::BTreeMap;
use std::process::exit;
use std::time::{Duration, Instant};
use stratum_observer::client::Client;
use stratum_observer::config;
use stratum_observer::database::{db_writer_task, DEFAULT_RETRY_DELAY};
use stratum_observer::websocket::websocket_sender_task;

// Exit codes, so a service manager can tell why we stopped. There is no way
// for this program to finish its work, so it never stops with 0 on its own.
// A panic on the main task, for example over a configuration that cannot be
// loaded, ends it with 101 instead.
const EXIT_WEBSOCKET_STOPPED: i32 = 1;
const EXIT_DATABASE_STOPPED: i32 = 2;
const EXIT_NOTHING_TO_DO: i32 = 3;
const EXIT_NO_POOLS_LEFT: i32 = 4;

// How often to write a line saying how many jobs each pool sent. Without it a
// healthy process says nothing at all after starting up, so a pool that went
// quiet stays unnoticed. Jobs are counted as they come in from the pools,
// before they are handed on, so jobs the database refuses are counted too.
const JOB_SUMMARY_INTERVAL: Duration = Duration::from_secs(600);

#[async_std::main]
async fn main() {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();
    let config = match config::load_config() {
        Ok(c) => c,
        Err(e) => panic!("could not load config: {}", e),
    };

    let (job_sender, job_receiver) = unbounded();

    for pool in config.pools.clone() {
        let js = job_sender.clone();
        task::spawn(async move {
            debug!("Spawned task for pool: '{}'", pool.name);
            // reopen the connection when a client or we close the connection
            loop {
                Client::run(&pool, js.clone()).await;
            }
        });
    }
    // Only the pool tasks may keep the job channel open. Once all of them are
    // gone, waiting for a job fails and we stop below instead of waiting
    // forever.
    drop(job_sender);

    let enable_database = config.postgresql_url.is_some();
    let enable_websocket = config.websocket_address.is_some();
    if !enable_database && !enable_websocket {
        warn!("Neither postgresql_url nor websocket_address are set: nothing to do");
        exit(EXIT_NOTHING_TO_DO)
    }

    let (db_sender, db_receiver) = unbounded();
    let (websocket_sender, websocket_receiver) = unbounded();

    // websocket sender task
    if let Some(ws_addr) = config.websocket_address.clone() {
        task::spawn(async move {
            match websocket_sender_task(websocket_receiver, &ws_addr).await {
                Ok(()) => error!("The websocket server on {} stopped listening", ws_addr),
                Err(e) => error!("Could not start websocket server on {}: {}", ws_addr, e),
            }
            exit(EXIT_WEBSOCKET_STOPPED)
        });
    } else {
        websocket_sender.close();
        websocket_receiver.close();
    }

    // database writer task
    if let Some(db_url) = config.postgresql_url.clone() {
        task::spawn(async move {
            db_writer_task(db_receiver, &db_url, DEFAULT_RETRY_DELAY).await;
            error!("The database writer stopped");
            exit(EXIT_DATABASE_STOPPED)
        });
    } else {
        db_sender.close();
        db_receiver.close();
    }

    // Start counting at zero for every configured pool, so a pool that never
    // sends us anything shows up in the summary below as well.
    let mut jobs_per_pool: BTreeMap<String, u64> =
        config.pools.iter().map(|p| (p.name.clone(), 0)).collect();
    let mut last_summary = Instant::now();

    // Hand every job on to the database writer and the websocket server.
    // Stopping here means something is broken. Returning from main would
    // report success and keep a service manager from restarting us, so we
    // exit with a code that says what broke. The senders stay open until we
    // exit, so the database writer never sees its channel close and stops
    // with a code of its own first.
    let exit_code = loop {
        // Wait for a job, but no longer than it takes for the next summary to
        // be due, so the summary is also written when no pool sends anything
        // at all.
        let until_summary = JOB_SUMMARY_INTERVAL.saturating_sub(last_summary.elapsed());
        match future::timeout(until_summary, job_receiver.recv()).await {
            Ok(Ok(job)) => {
                *jobs_per_pool.entry(job.pool.name.clone()).or_insert(0) += 1;
                // Sending only fails once the task on the other end has
                // stopped and dropped its receiver. That task may be about to
                // exit with its own code, so we use the same one.
                if enable_database && db_sender.send(job.clone()).await.is_err() {
                    error!("The database writer stopped taking jobs");
                    break EXIT_DATABASE_STOPPED;
                }
                if enable_websocket && websocket_sender.send(job).await.is_err() {
                    error!("The websocket server stopped taking jobs");
                    break EXIT_WEBSOCKET_STOPPED;
                }
            }
            Ok(Err(_)) => {
                // A pool task tries again for as long as it runs, so they are
                // only all gone when each of them panicked.
                error!("No pool task is left to send us jobs");
                break EXIT_NO_POOLS_LEFT;
            }
            // No job arrived before the summary was due.
            Err(_) => {}
        }

        if last_summary.elapsed() >= JOB_SUMMARY_INTERVAL {
            let counted: Vec<String> = jobs_per_pool
                .iter()
                // Pool names may contain spaces, so they are quoted.
                .map(|(pool, jobs)| format!("{:?}={}", pool, jobs))
                .collect();
            info!(
                "jobs received in the last {}s: {}",
                JOB_SUMMARY_INTERVAL.as_secs(),
                counted.join(" ")
            );
            for jobs in jobs_per_pool.values_mut() {
                *jobs = 0;
            }
            last_summary = Instant::now();
        }
    };
    exit(exit_code)
}
