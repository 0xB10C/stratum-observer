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
use stratum_observer::database::db_writer_task;
use stratum_observer::websocket::websocket_sender_task;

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

    let enable_database = config.postgresql_url.is_some();
    let enable_websocket = config.websocket_address.is_some();
    if !enable_database && !enable_websocket {
        warn!("Neither postgresql_url nor websocket_address are set: nothing to do");
        exit(3)
    }

    let (db_sender, db_receiver) = unbounded();
    let (websocket_sender, websocket_receiver) = unbounded();

    // websocket sender task
    if let Some(ws_addr) = config.websocket_address.clone() {
        task::spawn(async move {
            websocket_sender_task(websocket_receiver, &ws_addr).await;
            exit(1)
        });
    } else {
        websocket_sender.close();
        websocket_receiver.close();
    }

    // database writer task
    if let Some(db_url) = config.postgresql_url.clone() {
        task::spawn(async move {
            db_writer_task(db_receiver, &db_url).await;
            exit(2)
        });
    } else {
        db_sender.close();
        db_receiver.close();
    }

    // Start counting at zero for every configured pool, so a pool that never
    // sends us anything shows up in the summary below as well.
    let mut jobs_per_pool: BTreeMap<String, u64> =
        config.pools.iter().map(|p| (p.name.clone(), 0)).collect();

    // main task
    // handles new jobs
    task::spawn(async move {
        let mut last_summary = Instant::now();
        loop {
            // Wait for a job, but no longer than it takes for the next
            // summary to be due, so the summary is also written when no pool
            // sends anything at all.
            let until_summary = JOB_SUMMARY_INTERVAL.saturating_sub(last_summary.elapsed());
            match future::timeout(until_summary, job_receiver.recv()).await {
                Ok(Ok(job)) => {
                    *jobs_per_pool.entry(job.pool.name.clone()).or_insert(0) += 1;
                    if enable_database {
                        if let Err(e) = db_sender.send(job.clone()).await {
                            error!("could not send a job to the database task: {}", e);
                            break;
                        }
                    }
                    if enable_websocket {
                        if let Err(e) = websocket_sender.send(job).await {
                            error!("could not send a job to the websocket task: {}", e);
                            break;
                        }
                    }
                }
                Ok(Err(e)) => {
                    error!("could not receive a new job in main thread: {}", e);
                    break;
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
        }
        info!("main loop exited..")
    })
    .await;
}
