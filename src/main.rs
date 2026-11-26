use async_channel::unbounded;
use async_std::task;
use env_logger::Env;
use log::{debug, error, warn};
use std::process::exit;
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

    // Hand every job on to the database writer and the websocket server.
    // Stopping here means something is broken. Returning from main would
    // report success and keep a service manager from restarting us, so we
    // exit with a code that says what broke. The senders stay open until we
    // exit, so the database writer never sees its channel close and stops
    // with a code of its own first.
    let exit_code = loop {
        let job = match job_receiver.recv().await {
            Ok(job) => job,
            Err(_) => {
                // A pool task tries again for as long as it runs, so they are
                // only all gone when each of them panicked.
                error!("No pool task is left to send us jobs");
                break EXIT_NO_POOLS_LEFT;
            }
        };
        // Sending only fails once the task on the other end has stopped and
        // dropped its receiver. That task may be about to exit with its own
        // code, so we use the same one.
        if enable_database && db_sender.send(job.clone()).await.is_err() {
            error!("The database writer stopped taking jobs");
            break EXIT_DATABASE_STOPPED;
        }
        if enable_websocket && websocket_sender.send(job).await.is_err() {
            error!("The websocket server stopped taking jobs");
            break EXIT_WEBSOCKET_STOPPED;
        }
    };
    exit(exit_code)
}
