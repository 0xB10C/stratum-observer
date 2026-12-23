//! Tests that run the stratum client against a fake pool.

mod fake_pool;

use async_channel::{unbounded, Receiver};
use async_std::future::timeout;
use async_std::task;
use fake_pool::{Behaviour, Configure, FakePool};
use std::time::Duration;
use stratum_observer::client::Client;
use stratum_observer::types::{JobUpdate, Pool};
use stratum_observer::utils::encode_hex;

const POOL_USER: &str = "test.worker";
const POOL_PASSWORD: &str = "a password";

/// How long a test waits for something that should happen right away.
const SOON: Duration = Duration::from_secs(10);

fn pool(name: &str, endpoint: &str, max_lifetime: Option<u32>) -> Pool {
    Pool {
        name: name.to_string(),
        endpoint: endpoint.to_string(),
        user: POOL_USER.to_string(),
        password: Some(POOL_PASSWORD.to_string()),
        max_lifetime,
    }
}

/// Starts a client against the given pool in the background and hands back the
/// end of the channel the jobs arrive on.
fn run_client(pool: Pool) -> Receiver<JobUpdate<'static>> {
    let (job_sender, job_receiver) = unbounded();
    task::spawn(async move {
        Client::run(&pool, job_sender).await;
    });
    job_receiver
}

/// Waits for the next job the client hands on.
async fn next_job(jobs: &Receiver<JobUpdate<'static>>) -> JobUpdate<'static> {
    timeout(SOON, jobs.recv())
        .await
        .expect("a job should arrive before the timeout")
        .expect("the job channel should still be open")
}

#[async_std::test]
async fn a_job_from_the_pool_becomes_a_job_update() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    let jobs = run_client(pool("Fake Pool", &server.address, Some(15)));

    let job = next_job(&jobs).await;
    assert_eq!(job.pool.name, "Fake Pool");
    // The extranonce1 and its size come from the subscribe answer, the rest
    // from the job itself.
    assert_eq!(encode_hex(job.extranonce1.as_ref()), fake_pool::EXTRANONCE1);
    assert_eq!(job.extranonce2_size, fake_pool::EXTRANONCE2_SIZE);
    assert_eq!(job.job.job_id, fake_pool::JOB_ID);
    assert!(job.job.clean_jobs);
    assert_eq!(job.job.version.0, fake_pool::HEADER_VERSION);
    assert_eq!(job.job.bits.0, fake_pool::HEADER_BITS);
    assert_eq!(job.job.time.0, fake_pool::HEADER_TIME);
    assert_eq!(job.job.merkle_branch.len(), 2);

    // The two coinbase parts plus the extranonces add up to a coinbase we can
    // read the height, the tag and the payout from.
    assert!(job.coinbase().is_ok(), "the coinbase should deserialize");
    let coinbase = job.coinbase_info();
    assert_eq!(coinbase.height, fake_pool::COINBASE_HEIGHT);
    assert_eq!(coinbase.tag, fake_pool::COINBASE_TAG);
    assert_eq!(coinbase.value_sum, fake_pool::COINBASE_VALUE);
    assert_eq!(coinbase.output_count, fake_pool::COINBASE_OUTPUT_COUNT);
}
