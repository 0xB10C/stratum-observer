//! Tests that run the stratum client against a fake pool.

mod fake_pool;

use async_channel::{unbounded, Receiver};
use async_std::future::timeout;
use async_std::net::TcpListener;
use async_std::task;
use fake_pool::{Behaviour, Configure, FakePool};
use std::future::{poll_fn, Future};
use std::task::Poll;
use std::time::Duration;
use stratum_observer::client::Client;
use stratum_observer::types::{JobUpdate, Pool};
use stratum_observer::utils::encode_hex;
use sv1_api::json_rpc;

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

/// Starts a client against the given pool in the background. Hands back the
/// task it runs in, so a test can wait for `run` to return, and the end of the
/// channel the jobs arrive on.
fn start_client(pool: Pool) -> (task::JoinHandle<()>, Receiver<JobUpdate<'static>>) {
    let (job_sender, job_receiver) = unbounded();
    let handle = task::spawn(async move {
        Client::run(&pool, job_sender).await;
    });
    (handle, job_receiver)
}

/// Waits for the client to hang up on the pool, then checks that `run` does
/// not return right away: the caller in `main.rs` connects again as soon as
/// it does, and for some reasons to give up on a pool that would only run
/// into the same thing again. The test does not sit out the wait, it cancels
/// the client instead.
async fn hangs_up_and_waits(server: &FakePool, mut run: task::JoinHandle<()>) {
    timeout(SOON, server.client_gone.recv())
        .await
        .expect("the client should hang up on the pool")
        .expect("the channel should still be open");
    assert!(
        timeout(Duration::from_secs(1), &mut run).await.is_err(),
        "the client should wait before handing the pool back to the caller"
    );
    run.cancel().await;
}

/// Waits for the client to give up on its connection and return, the way the
/// caller in `main.rs` needs it to to open a new one.
async fn run_returns(run: task::JoinHandle<()>) {
    timeout(SOON, run)
        .await
        .expect("the client should give up on the connection and return");
}

/// Asserts that no job is handed on, within the time one would be.
async fn no_job(jobs: &Receiver<JobUpdate<'static>>) {
    match timeout(Duration::from_secs(2), jobs.recv()).await {
        Err(_) => {}
        // The client gave up on the connection, so there is nobody left to
        // send a job either.
        Ok(Err(_)) => {}
        Ok(Ok(job)) => panic!(
            "no job should have been handed on, got job '{}' with an extranonce2 of {} bytes",
            job.job.job_id, job.extranonce2_size
        ),
    }
}

/// Waits for the next request the client sends to the pool.
async fn next_request(server: &FakePool) -> json_rpc::StandardRequest {
    let line = timeout(SOON, server.requests.recv())
        .await
        .expect("the client should send a request before the timeout")
        .expect("the request channel should still be open");
    serde_json::from_str(&line)
        .unwrap_or_else(|e| panic!("the client should send a stratum request: {} - {}", e, line))
}

/// Waits for the next job the client hands on.
async fn next_job(jobs: &Receiver<JobUpdate<'static>>) -> JobUpdate<'static> {
    timeout(SOON, jobs.recv())
        .await
        .expect("a job should arrive before the timeout")
        .expect("the job channel should still be open")
}

/// Collects the warnings and errors the client logs, so a test can check that
/// a problem was reported and not just swallowed.
mod log_capture {
    use log::{LevelFilter, Log, Metadata, Record};
    use std::sync::{Mutex, Once};

    static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static LOGGER: Capture = Capture;
    static START: Once = Once::new();

    struct Capture;

    impl Log for Capture {
        fn enabled(&self, _: &Metadata) -> bool {
            true
        }
        fn log(&self, record: &Record) {
            if let Ok(mut messages) = MESSAGES.lock() {
                messages.push(record.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    /// Starts collecting. Every test that looks at the log calls this; only the
    /// first call does anything, as a process has a single logger.
    pub fn start() {
        START.call_once(|| {
            let _ = log::set_logger(&LOGGER);
            log::set_max_level(LevelFilter::Warn);
        });
    }

    /// Whether anything logged so far contains the given text.
    pub fn logged(text: &str) -> bool {
        MESSAGES
            .lock()
            .map(|messages| messages.iter().any(|message| message.contains(text)))
            .unwrap_or(false)
    }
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

/// A pool may hand out a new extranonce in the middle of a session. From then
/// on it builds its coinbases with that one.
#[async_std::test]
async fn a_new_extranonce_is_used_for_the_jobs_that_follow() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    let jobs = run_client(pool("Fake Pool", &server.address, Some(15)));

    let first = next_job(&jobs).await;
    assert_eq!(
        encode_hex(first.extranonce1.as_ref()),
        fake_pool::EXTRANONCE1
    );

    for line in [
        fake_pool::set_extranonce("aabbccddee", "2"),
        fake_pool::notify(),
    ] {
        server
            .to_client
            .send(format!("{}\n", line))
            .await
            .expect("the pool should be able to send to the client");
    }

    let second = next_job(&jobs).await;
    assert_eq!(encode_hex(second.extranonce1.as_ref()), "aabbccddee");
    assert_eq!(second.extranonce2_size, 2);
}

/// A real extranonce2 is a handful of bytes. A pool that asks for more than
/// the client takes from a pool must not get a job recorded with it: every
/// coinbase the client reports is built by allocating that many bytes.
#[async_std::test]
async fn an_implausible_extranonce_size_in_the_subscribe_answer_is_refused() {
    log_capture::start();
    let name = "Greedy Subscribe";
    let server = FakePool::start(Behaviour::SubscribeResult(format!(
        r#"[[["mining.notify","abc"]],"f11f9113",{}]"#,
        1u64 << 40
    )))
    .await;
    // No max lifetime: nothing but the answer itself can end this run.
    let (run, jobs) = start_client(pool(name, &server.address, None));

    run_returns(run).await;
    no_job(&jobs).await;
    assert!(
        log_capture::logged(&format!("'{}' asked for an extranonce2 of", name)),
        "the client should report the size it refused"
    );
}

/// A pool can hand out a new extranonce in the middle of a session, with a new
/// size for the extranonce2 - which is just as unbelievable there.
#[async_std::test]
async fn an_implausible_extranonce_size_from_a_set_extranonce_is_refused() {
    log_capture::start();
    let name = "Greedy Extranonce";
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the new extranonce can end this run.
    let (run, jobs) = start_client(pool(name, &server.address, None));
    let first = next_job(&jobs).await;
    assert_eq!(first.extranonce2_size, fake_pool::EXTRANONCE2_SIZE);

    server
        .send(&fake_pool::set_extranonce(
            "aabbccddee",
            &(1u64 << 40).to_string(),
        ))
        .await;
    server.send(&fake_pool::notify()).await;

    no_job(&jobs).await;
    run_returns(run).await;
    assert!(
        log_capture::logged(&format!("'{}' asked for an extranonce2 of", name)),
        "the client should report the size it refused"
    );
    // That is all it reports: the job behind the new extranonce goes with the
    // connection, and nothing is ignored.
    assert!(
        !log_capture::logged(&format!("'{}' sent a job before", name)),
        "the job that came after the refused extranonce should not be handled"
    );
    assert!(
        !log_capture::logged(&format!("could not handle '{}'", name)),
        "the refused extranonce should not be reported as ignored"
    );
}

#[async_std::test]
async fn the_client_configures_subscribes_and_authorizes() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // Hold on to the jobs: a client nobody listens to gives up.
    let _jobs = run_client(pool("Fake Pool", &server.address, Some(15)));

    let configure = next_request(&server).await;
    assert_eq!(configure.method, "mining.configure");

    let subscribe = next_request(&server).await;
    assert_eq!(subscribe.method, "mining.subscribe");
    assert_eq!(
        subscribe.params,
        serde_json::json!(["stratum-observer"]),
        "the client should name itself when subscribing"
    );

    let authorize = next_request(&server).await;
    assert_eq!(authorize.method, "mining.authorize");
    assert_eq!(
        authorize.params,
        serde_json::json!([POOL_USER, POOL_PASSWORD]),
        "the client should authorize with the user and password of the pool"
    );

    assert!(
        configure.id < subscribe.id && subscribe.id < authorize.id,
        "every request should have its own, growing id, got {}, {} and {}",
        configure.id,
        subscribe.id,
        authorize.id
    );
}

/// The methods of everything the client has sent to the pool so far.
fn requests_so_far(server: &FakePool) -> Vec<String> {
    let mut methods = vec![];
    while let Ok(line) = server.requests.try_recv() {
        let request: json_rpc::StandardRequest = serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!("the client should send stratum requests: {} - {}", e, line)
        });
        methods.push(request.method);
    }
    methods
}

/// A pool that does not answer the subscribe used to be asked again every
/// second, for as long as the connection was open. Asking once is enough:
/// without an answer there is nothing to observe, so the client gives up on
/// the connection and lets the caller open a new one - after a while, as the
/// pool is not likely to answer the next connection right away either.
#[async_std::test]
async fn a_pool_that_does_not_answer_the_subscribe_is_only_asked_once() {
    log_capture::start();
    let name = "Silent Subscribe";
    let server = FakePool::start(Behaviour::NeverAnswerSubscribe).await;
    // No max lifetime: only the unanswered subscribe can end this connection.
    let (run, _jobs) = start_client(pool(name, &server.address, None));

    task::sleep(Duration::from_secs(4)).await;
    let methods = requests_so_far(&server);
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "mining.subscribe")
            .count(),
        1,
        "the pool should have been asked to subscribe once, got {:?}",
        methods
    );

    hangs_up_and_waits(&server, run).await;
    assert!(
        log_capture::logged(&format!(
            "Pool '{}' did not answer our subscribe within 10s: giving up on the connection and waiting 50s",
            name
        )),
        "the client should report the subscribe that went unanswered, and that it waits"
    );
}

/// A pool may answer the subscribe before the configure, or both at once. The
/// answer to the configure sets the status the library keeps back to
/// configured, so a client that waited for the status to say subscribed could
/// miss the answer to its subscribe and give up on a pool that works.
#[async_std::test]
async fn a_pool_that_answers_the_subscribe_first_still_gets_a_job_through() {
    let server = FakePool::start(Behaviour::AnswerSubscribeFirst).await;
    let (run, jobs) = start_client(pool("Hasty Pool", &server.address, None));

    let job = next_job(&jobs).await;
    assert_eq!(job.job.job_id, fake_pool::JOB_ID);
    assert_eq!(encode_hex(job.extranonce1.as_ref()), fake_pool::EXTRANONCE1);
    run.cancel().await;
}

/// `mining.configure` is optional, so a pool may not answer it at all. The
/// client has to carry on regardless.
#[async_std::test]
async fn a_pool_that_ignores_the_configure_still_gets_a_job_through() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Ignore)).await;
    let jobs = run_client(pool("Quiet Pool", &server.address, Some(15)));

    let job = next_job(&jobs).await;
    assert_eq!(job.job.job_id, fake_pool::JOB_ID);
    assert_eq!(encode_hex(job.extranonce1.as_ref()), fake_pool::EXTRANONCE1);
}

/// Both the extranonce1 and the size of the extranonce2 come out of the answer
/// to the subscribe, and the coinbase of a job can not be put back together
/// without them. Until that answer arrives the client only holds placeholders,
/// so a job that comes in early would be recorded with made up values - and a
/// pool whose extranonce happens to have the same shape would leave rows that
/// look perfectly healthy.
#[async_std::test]
async fn a_job_before_the_subscribe_answer_is_not_recorded() {
    log_capture::start();
    let name = "Early Job";
    let server = FakePool::start(Behaviour::NeverAnswerSubscribe).await;
    // No max lifetime, so nothing hurries the connection along.
    let (run, jobs) = start_client(pool(name, &server.address, None));
    // Wait until the client has asked for the extranonce it is missing.
    loop {
        if next_request(&server).await.method == "mining.subscribe" {
            break;
        }
    }

    server.send(&fake_pool::notify()).await;

    no_job(&jobs).await;
    assert!(
        log_capture::logged(&format!("'{}' sent a job before", name)),
        "the client should report the job it dropped"
    );
    drop(run);
}

/// The jobs are the whole point of a connection, so a client whose jobs go
/// nowhere stops and lets the caller decide what to do.
#[async_std::test]
async fn the_client_stops_when_nobody_listens_for_its_jobs() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: only the jobs going nowhere can end this run.
    let pool = pool("Fake Pool", &server.address, None);
    let (job_sender, jobs) = unbounded::<JobUpdate<'static>>();
    drop(jobs);

    timeout(SOON, Client::run(&pool, job_sender))
        .await
        .expect("the client should stop once there is nobody to send jobs to");
}

#[async_std::test]
async fn the_client_gives_up_when_the_pool_closes_the_connection() {
    let server = FakePool::start(Behaviour::CloseImmediately).await;
    // No max lifetime, so the closed connection is the only thing that can
    // end this run. Waiting for the lifetime would take minutes.
    let pool = pool("Rude Pool", &server.address, None);
    let (job_sender, _jobs) = unbounded();

    timeout(Duration::from_secs(5), Client::run(&pool, job_sender))
        .await
        .expect("the client should notice that the pool closed the connection");
}

/// A pool that hangs up on a connection it has been serving. Nothing more is
/// sent on it afterwards, so only the closed connection itself can tell the
/// client to stop.
///
/// This test passes with the old reader, too: the moment in which another task
/// holds the client is too short to hit here. The unit test
/// `the_client_is_shut_down_even_while_it_is_busy` is the one that guards the
/// fix; this one shows the whole client stopping on a closed connection.
#[async_std::test]
async fn the_client_gives_up_when_the_pool_hangs_up_on_a_working_connection() {
    let server = FakePool::start(Behaviour::CloseAfterHandshake).await;
    // No max lifetime and no job timeout to fall back on: waiting for either
    // would take minutes.
    let pool = pool("Fickle Pool", &server.address, None);
    let (job_sender, jobs) = unbounded();

    let run = task::spawn(async move { Client::run(&pool, job_sender).await });
    // The job the pool sent before hanging up still gets through.
    let job = next_job(&jobs).await;
    assert_eq!(job.job.job_id, fake_pool::JOB_ID);

    timeout(Duration::from_secs(5), run)
        .await
        .expect("the client should notice that the pool hung up");
}

#[async_std::test]
async fn the_client_hangs_up_once_the_connection_is_too_old() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    let pool = pool("Short Lived", &server.address, Some(1));
    let (job_sender, _jobs) = unbounded();

    timeout(Duration::from_secs(5), Client::run(&pool, job_sender))
        .await
        .expect("the client should hang up once the connection reached its age");

    timeout(SOON, server.client_gone.recv())
        .await
        .expect("the pool should see the connection go away")
        .expect("the channel should still be open");
}

/// A pool that will not authorize us sends us no jobs, so there is nothing to
/// wait for. The client used to stay on the connection until it reached its
/// age, which hid the problem for ten minutes at a time. It hangs up right
/// away now, but waits before it hands the pool back to the caller: the pool
/// would only refuse us again, and might ban us for asking every few seconds.
async fn a_pool_that_refuses_the_authorize(name: &str, response: &str) {
    log_capture::start();
    let server = FakePool::start(Behaviour::RefuseAuthorize(response.to_string())).await;
    // No max lifetime: only the refusal itself can end this connection.
    let (run, jobs) = start_client(pool(name, &server.address, None));

    hangs_up_and_waits(&server, run).await;
    no_job(&jobs).await;
    assert!(
        log_capture::logged(&format!(
            "'{}' refused to authorize '{}': giving up on the connection and waiting 60s",
            name, POOL_USER
        )),
        "the client should report that it was not authorized, and that it waits"
    );
}

#[async_std::test]
async fn a_pool_that_says_no_to_the_authorize_is_given_up_on() {
    a_pool_that_refuses_the_authorize("Unwelcoming Pool", r#""error":null,"result":false"#).await;
}

#[async_std::test]
async fn a_pool_that_answers_the_authorize_with_an_error_is_given_up_on() {
    a_pool_that_refuses_the_authorize(
        "Erroring Pool",
        r#""error":{"code":24,"message":"Unauthorized worker","data":null},"result":null"#,
    )
    .await;
}

/// Once the client has stopped, nothing of it keeps running. The jobs channel
/// closes as soon as the last task holding the client has ended, so it tells
/// us whether one of them is still around.
#[async_std::test]
async fn nothing_of_the_client_keeps_running_once_it_has_stopped() {
    let server = FakePool::start(Behaviour::CloseImmediately).await;
    // No max lifetime: a task that keeps going would only end with it, which
    // takes minutes.
    let pool = pool("Rude Pool", &server.address, None);
    let (job_sender, jobs) = unbounded();

    timeout(Duration::from_secs(5), Client::run(&pool, job_sender))
        .await
        .expect("the client should notice that the pool closed the connection");

    assert!(
        timeout(SOON, jobs.recv())
            .await
            .expect("the jobs channel should close before the timeout")
            .is_err(),
        "no job should arrive from a pool that closed the connection"
    );
}

/// How a client run against a port that refuses the first connection ended.
#[derive(Debug, PartialEq, Eq)]
enum Retry {
    /// The client returned instead of trying again.
    GaveUp,
    /// The client connected again once the port was listening.
    CameBack,
    /// Another socket took the port before the test could listen on it.
    PortTaken,
}

/// Runs a client against a port nothing listens on, starts listening on the
/// port once the client's first attempt was refused, and waits for the client
/// to come back.
async fn refuse_then_listen() -> Retry {
    let address = fake_pool::closed_address().await;
    let pool = pool("Closed Port", &address, None);
    let (job_sender, _jobs) = unbounded();

    let mut client = Box::pin(Client::run(&pool, job_sender));
    let mut pool_side = Box::pin(async {
        task::sleep(Duration::from_millis(200)).await;
        let listener = match TcpListener::bind(&address).await {
            Ok(listener) => listener,
            Err(_) => return Retry::PortTaken,
        };
        timeout(SOON, listener.accept())
            .await
            .expect("the client should try the pool again before the timeout")
            .expect("the fake pool should be able to accept the connection");
        Retry::CameBack
    });

    // The client is polled first. Its first poll makes the connect call, so
    // the first attempt is over before the pool side starts listening.
    poll_fn(|cx| {
        if client.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Retry::GaveUp);
        }
        pool_side.as_mut().poll(cx)
    })
    .await
}

#[async_std::test]
async fn the_client_keeps_trying_a_pool_that_refuses_the_connection() {
    // The port is free while the client's first attempt is refused, so another
    // socket may take it before the test listens on it. Then the test starts
    // over on another port.
    for _ in 0..10 {
        match refuse_then_listen().await {
            Retry::PortTaken => continue,
            outcome => {
                assert_eq!(
                    outcome,
                    Retry::CameBack,
                    "the client should keep trying to reach the pool instead of returning"
                );
                return;
            }
        }
    }
    panic!("another socket took the port every time the test tried");
}

/// An endpoint we can not even work out an address for must not take the pool
/// down: the caller of `run` keeps calling it, so returning lets it try again.
#[async_std::test]
async fn the_client_returns_on_an_endpoint_it_can_not_resolve() {
    let pool = pool("Broken Endpoint", "not-an-endpoint", None);
    let (job_sender, _jobs) = unbounded();

    timeout(SOON, Client::run(&pool, job_sender))
        .await
        .expect("the client should return so that the caller can try again");
}

/// Nothing capped how long a line from a pool could be, so a pool could make
/// the client hold on to as much memory as it liked just by not sending a
/// newline.
#[async_std::test]
async fn an_overlong_line_ends_the_connection() {
    log_capture::start();
    let name = "Long Line";
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the line itself can end this run.
    let (run, jobs) = start_client(pool(name, &server.address, None));
    assert_eq!(next_job(&jobs).await.job.job_id, fake_pool::JOB_ID);

    // One byte more than the client takes, a mebibyte.
    server.send(&"x".repeat(1024 * 1024 + 1)).await;

    run_returns(run).await;
    assert!(
        log_capture::logged(&format!("'{}' sent a line of more than", name)),
        "the client should report the line it refused to read"
    );
}

/// A pool that pays many miners right from the coinbase sends coinbase parts
/// of tens of kilobytes. A job that long has to be handed on like any other:
/// a line the client refuses costs it the connection, and as the next
/// connection would get the same job, the pool would be lost for good.
#[async_std::test]
async fn a_job_of_hundreds_of_kilobytes_is_handed_on() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the long line can end this run.
    let (run, jobs) = start_client(pool("Huge Job", &server.address, None));
    assert_eq!(next_job(&jobs).await.job.merkle_branch.len(), 2);

    // The fake pool's coinbase parts are fixed, so it is the merkle branch
    // that makes this job long: four thousand nodes are about 270 kilobytes.
    const NODES: usize = 4_000;
    let branch: Vec<String> = (0..NODES).map(|node| format!("{:064x}", node)).collect();
    let line = fake_pool::notify_with(&branch, "21048000", "17031abe", "66bca309");
    assert!(
        (200_000..1_000_000).contains(&line.len()),
        "the job should be hundreds of kilobytes long, is {} bytes",
        line.len()
    );
    server.send(&line).await;

    let job = next_job(&jobs).await;
    assert_eq!(job.job.merkle_branch.len(), NODES);
    run.cancel().await;
}

/// A job with a long merkle branch is a few kilobytes of JSON, and a pool is
/// free to send one. Only a line far longer than any job is a pool filling our
/// memory, so a long but real job has to be handed on like any other - a
/// client that refused those would lose the jobs of whole pools.
#[async_std::test]
async fn a_long_but_real_job_is_handed_on() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the long line can end this run.
    let (run, jobs) = start_client(pool("Long Job", &server.address, None));
    assert_eq!(next_job(&jobs).await.job.merkle_branch.len(), 2);

    // A hundred nodes of 32 bytes make about seven kilobytes of JSON: many
    // times the job of the handshake, and far less than the line we refuse.
    const NODES: usize = 100;
    let branch: Vec<String> = (0..NODES).map(|node| format!("{:064x}", node)).collect();
    let line = fake_pool::notify_with(&branch, "21048000", "17031abe", "66bca309");
    assert!(
        (4_000..60_000).contains(&line.len()),
        "the job should be long for a job and short enough to be read, is {} bytes",
        line.len()
    );
    server.send(&line).await;

    let job = next_job(&jobs).await;
    assert_eq!(
        job.job.merkle_branch.len(),
        NODES,
        "the long job should be handed on with its whole merkle branch"
    );
    drop(run);
}

/// A pool can hang up in the middle of a line, leaving the last line without
/// the newline that ends it. What it sent before hanging up is still a job, so
/// it is handed on rather than lost with the connection.
#[async_std::test]
async fn the_last_line_of_a_pool_that_hangs_up_is_handed_on() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the closed connection can end this run.
    let (run, jobs) = start_client(pool("Abrupt Pool", &server.address, None));
    assert_eq!(next_job(&jobs).await.job.merkle_branch.len(), 2);

    // One more job, with no newline behind it, and then the pool is gone. The
    // single node of its merkle branch tells it apart from the job before.
    server
        .send_without_newline(&fake_pool::notify_with(
            &[fake_pool::MERKLE_BRANCH[0].to_string()],
            "21048000",
            "17031abe",
            "66bca309",
        ))
        .await;
    server.hang_up();

    let job = next_job(&jobs).await;
    assert_eq!(
        job.job.merkle_branch.len(),
        1,
        "the last line of the pool should have become a job"
    );
    run_returns(run).await;
}

/// The merkle branch of the job the fake pool sends.
fn merkle_branch() -> Vec<String> {
    fake_pool::MERKLE_BRANCH
        .iter()
        .map(|node| node.to_string())
        .collect()
}

/// Runs a client against a pool that speaks stratum until it has handed on its
/// first job, then sends it the given line. The client has to report the line
/// and give up on the connection: the task that handles the messages is also
/// the one that hands on the jobs and closes a connection that goes quiet, so
/// a client that loses it is of no use to anybody. And as a pool that sends
/// such a line may well send it again, the client waits before it hands the
/// pool back to the caller.
async fn a_line_the_client_can_not_handle(name: &str, line: &str) {
    log_capture::start();
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    // No max lifetime: nothing but the line itself can end this connection.
    let (run, jobs) = start_client(pool(name, &server.address, None));
    assert_eq!(next_job(&jobs).await.job.job_id, fake_pool::JOB_ID);

    server.send(line).await;

    hangs_up_and_waits(&server, run).await;
    assert!(
        log_capture::logged(&format!(
            "A message from '{}' crashed the stratum message parser: giving up on the connection and waiting 30s",
            name
        )),
        "the client should report the message it could not handle, and that it waits"
    );
}

/// The library the client parses stratum with works out how many zeros it has
/// to put in front of a hex field by subtracting its length from eight - on an
/// unsigned number. In a build that checks for overflow, as a test build does,
/// one field of one job that is longer than that panics.
#[async_std::test]
async fn a_job_with_an_overlong_version_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Long Version",
        &fake_pool::notify_with(&merkle_branch(), "210480000", "17031abe", "66bca309"),
    )
    .await;
}

#[async_std::test]
async fn a_job_with_overlong_bits_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Long Bits",
        &fake_pool::notify_with(&merkle_branch(), "21048000", "17031abe0", "66bca309"),
    )
    .await;
}

#[async_std::test]
async fn a_job_with_an_overlong_time_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Long Time",
        &fake_pool::notify_with(&merkle_branch(), "21048000", "17031abe", "66bca3090"),
    )
    .await;
}

#[async_std::test]
async fn an_overlong_version_mask_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Long Mask",
        r#"{"id":null,"method":"mining.set_version_mask","params":["1fffe0000"]}"#,
    )
    .await;
}

/// A merkle branch holds hashes, and the library insists on all of them being
/// 32 bytes long - by unwrapping.
#[async_std::test]
async fn a_job_with_a_short_merkle_branch_entry_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Short Branch",
        &fake_pool::notify_with(
            &["00112233".to_string()],
            "21048000",
            "17031abe",
            "66bca309",
        ),
    )
    .await;
}

/// `mining.submit` is a message a miner sends, not one it gets, but the library
/// reads every message it is handed before working out who it is for - and it
/// reads the time and the nonce of a submit by unwrapping.
#[async_std::test]
async fn an_unsolicited_submit_with_a_negative_time_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Odd Submit",
        r#"{"id":77,"method":"mining.submit","params":["test.worker","6a1f2f3c","aabbccdd",-5,1]}"#,
    )
    .await;
}

#[async_std::test]
async fn an_unsolicited_submit_with_a_fractional_nonce_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Fractional Submit",
        r#"{"id":78,"method":"mining.submit","params":["test.worker","6a1f2f3c","aabbccdd",1,1.5]}"#,
    )
    .await;
}

/// The same for the number of bits a miner may roll the version by, which a
/// pool has no business sending us at all.
#[async_std::test]
async fn an_unsolicited_configure_with_a_negative_bit_count_does_not_kill_the_client() {
    a_line_the_client_can_not_handle(
        "Odd Configure",
        concat!(
            r#"{"id":79,"method":"mining.configure","params":[["version-rolling"],"#,
            r#"{"version-rolling.mask":"1fffe000","version-rolling.min-bit-count":-5}]}"#
        ),
    )
    .await;
}

/// The answer to a subscribe holds a list of subscriptions, and the library
/// takes every entry of that list for a list of its own - by unwrapping.
#[async_std::test]
async fn a_subscribe_answer_the_client_can_not_read_does_not_kill_it() {
    log_capture::start();
    let name = "Odd Subscribe";
    let server = FakePool::start(Behaviour::SubscribeResult(
        r#"[["x"],"f11f9113",4]"#.to_string(),
    ))
    .await;
    // No max lifetime: nothing but the answer itself can end this connection.
    let (run, jobs) = start_client(pool(name, &server.address, None));

    hangs_up_and_waits(&server, run).await;
    no_job(&jobs).await;
    assert!(
        log_capture::logged(&format!("A message from '{}' crashed", name)),
        "the client should report the answer it could not read"
    );
}

/// A client that gave up on a connection is of no use if the caller can not
/// open a new one, which is all `main` does once `run` has returned.
#[async_std::test]
async fn the_caller_gets_a_job_on_the_connection_after_a_crashing_message() {
    let server = FakePool::start(Behaviour::Stratum(Configure::Answer)).await;
    let pool = pool("Second Chance", &server.address, None);
    let (job_sender, jobs) = unbounded();

    let run = task::spawn({
        let pool = pool.clone();
        let job_sender = job_sender.clone();
        async move { Client::run(&pool, job_sender).await }
    });
    assert_eq!(next_job(&jobs).await.job.job_id, fake_pool::JOB_ID);
    server
        .send(&fake_pool::notify_with(
            &merkle_branch(),
            "210480000",
            "17031abe",
            "66bca309",
        ))
        .await;
    hangs_up_and_waits(&server, run).await;

    // The caller tries again, as the loop in main.rs does once the wait is
    // over.
    let run = task::spawn(async move { Client::run(&pool, job_sender).await });
    assert_eq!(
        next_job(&jobs).await.job.job_id,
        fake_pool::JOB_ID,
        "the new connection should get its own job"
    );
    run.cancel().await;
}
