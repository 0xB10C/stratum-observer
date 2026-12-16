//! Tests for the websocket server that sends jobs to the connected clients.

mod common;

use async_std::future::timeout;
use async_std::task;
use common::*;
use serde_json::Value;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};
use stratum_observer::types::{JobUpdate, JobUpdateJson};
use stratum_observer::websocket::{
    websocket_sender_task, websocket_sender_task_with_listener,
    websocket_sender_task_with_listener_and_limit, JOB_QUEUE_CAPACITY, MAX_CLIENT_CONNECTIONS,
};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::WebSocket;

/// How long a test waits for something that should happen right away.
const WAIT: Duration = Duration::from_secs(5);
/// How long a test waits to be sure that nothing else arrives.
const QUIET: Duration = Duration::from_millis(250);
/// How much a server has to send to a client that does not read before the
/// sending blocks. The send and receive buffers of a loopback connection hold
/// a few megabytes, so it takes more than that. On Linux, the receive buffer
/// of a client that does not read stays small, but the send buffer of the
/// server grows up to the largest size in net.ipv4.tcp_wmem, 4 MiB unless
/// set otherwise. The tests leave the sizes of the buffers alone, so on a
/// machine where the send buffer may grow past this size, the tests that
/// need the sending to block do not show what they are about: some of them
/// pass without showing anything, and the one that needs a client to fall
/// behind twice fails.
const ENOUGH_TO_BLOCK: usize = 12 * 1024 * 1024;

/// A websocket client. It reads the messages on a thread of its own, because
/// reading from a websocket blocks, and hands them to the test through a
/// channel.
struct TestClient {
    messages: async_channel::Receiver<String>,
    /// A second handle on the TCP connection, so the test can hang up.
    connection: TcpStream,
}

impl TestClient {
    async fn connect(addr: SocketAddr) -> TestClient {
        let (message_sender, messages) = async_channel::unbounded();
        let (connection_sender, connection_receiver) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let (mut websocket, _) = match tungstenite::connect(format!("ws://{}", addr)) {
                Ok(c) => c,
                Err(e) => panic!("the client should be able to connect to {}: {}", addr, e),
            };
            let connection = match websocket.get_ref() {
                MaybeTlsStream::Plain(stream) => stream
                    .try_clone()
                    .expect("a second handle on the connection"),
                _ => panic!("the test connects without TLS"),
            };
            if connection_sender.send_blocking(connection).is_err() {
                return;
            }
            loop {
                match websocket.read() {
                    Ok(tungstenite::Message::Text(msg)) => {
                        if message_sender.send_blocking(msg).is_err() {
                            return;
                        }
                    }
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        });
        let connection = timeout(WAIT, connection_receiver.recv())
            .await
            .expect("connecting should not take long")
            .expect("the client thread should hand over the connection");
        TestClient {
            messages,
            connection,
        }
    }

    /// The next message the server sent, parsed as JSON.
    async fn next_message(&self) -> Value {
        let msg = timeout(WAIT, self.messages.recv())
            .await
            .expect("the client should receive a message")
            .expect("the client should still be connected");
        serde_json::from_str(&msg).expect("every message should be JSON")
    }

    /// All messages the server sent until it went quiet.
    async fn messages_until_quiet(&self) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(Ok(msg)) = timeout(QUIET, self.messages.recv()).await {
            messages.push(serde_json::from_str(&msg).expect("every message should be JSON"));
        }
        messages
    }

    async fn assert_quiet(&self) {
        let messages = self.messages_until_quiet().await;
        assert!(
            messages.is_empty(),
            "the client should not have received more messages, got {:?}",
            messages
        );
    }

    /// Waits until the server has closed the connection, without another
    /// message coming in first.
    async fn wait_until_disconnected(&self) {
        let next = timeout(WAIT, self.messages.recv())
            .await
            .expect("the server should close the connection");
        assert!(
            next.is_err(),
            "the client should not get another message, got {:?}",
            next
        );
    }

    fn hang_up(self) {
        let _ = self.connection.shutdown(std::net::Shutdown::Both);
    }
}

/// Waits until the server has read every job out of the channel. A server
/// that stopped reading them holds them up instead.
async fn assert_jobs_drain(sender: &async_channel::Sender<JobUpdate<'static>>) {
    let start = Instant::now();
    while !sender.is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the server should keep reading the jobs, {} of them are still waiting",
            sender.len()
        );
        task::sleep(Duration::from_millis(20)).await;
    }
}

/// Starts the websocket task on a port the operating system picks and returns
/// the address it listens on together with the channel jobs go into.
fn start_server() -> (SocketAddr, async_channel::Sender<JobUpdate<'static>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
    let addr = listener.local_addr().expect("the port that was picked");
    let (sender, receiver) = async_channel::unbounded();
    task::spawn(websocket_sender_task_with_listener(receiver, listener));
    (addr, sender)
}

/// Connects a client, collects the jobs the server sends right away and hangs
/// up again.
async fn job_snapshot(addr: SocketAddr) -> Vec<Value> {
    let client = TestClient::connect(addr).await;
    let messages = client.messages_until_quiet().await;
    client.hang_up();
    messages
}

/// Waits until a job by the given pool is one of the jobs a new client gets,
/// which means the server has read it from the channel.
async fn wait_until_known(addr: SocketAddr, pool_name: &str) -> Vec<Value> {
    for _ in 0..40 {
        let snapshot = job_snapshot(addr).await;
        if snapshot
            .iter()
            .any(|job| job["pool_name"] == Value::from(pool_name))
        {
            return snapshot;
        }
    }
    panic!(
        "the server never sent a job by '{}' to a new client",
        pool_name
    );
}

/// Connects a client and waits until it is known to the server, so that jobs
/// sent afterwards reach it. The server has to know at least one job already.
async fn connect_subscribed(addr: SocketAddr) -> TestClient {
    let client = TestClient::connect(addr).await;
    // Every new client first gets the most recent job per pool. Once those
    // arrived, the server has the client in its list of subscribers.
    let snapshot = client.messages_until_quiet().await;
    assert!(
        !snapshot.is_empty(),
        "a new client should get the jobs the server knows"
    );
    client
}

/// A websocket client that reads only when the test tells it to, one message
/// per [`SlowClient::read_more`]. While it does not read, the server's sends
/// pile up in the buffers of the connection and block once those are full.
struct SlowClient {
    messages: async_channel::Receiver<String>,
    /// The client reads one message per value sent here.
    credits: async_channel::Sender<()>,
    /// A second handle on the TCP connection, so the test can hang up.
    connection: TcpStream,
}

impl SlowClient {
    async fn connect(addr: SocketAddr) -> SlowClient {
        let (message_sender, messages) = async_channel::unbounded();
        let (credits, credit_receiver) = async_channel::unbounded::<()>();
        let (connection_sender, connection_receiver) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let (mut websocket, _) = match tungstenite::connect(format!("ws://{}", addr)) {
                Ok(c) => c,
                Err(e) => panic!("the client should be able to connect to {}: {}", addr, e),
            };
            let connection = match websocket.get_ref() {
                MaybeTlsStream::Plain(stream) => stream
                    .try_clone()
                    .expect("a second handle on the connection"),
                _ => panic!("the test connects without TLS"),
            };
            if connection_sender.send_blocking(connection).is_err() {
                return;
            }
            // Only read when the test allows it, so that the test decides
            // when the client falls behind and when it catches up again.
            while credit_receiver.recv_blocking().is_ok() {
                match websocket.read() {
                    Ok(tungstenite::Message::Text(msg)) => {
                        if message_sender.send_blocking(msg).is_err() {
                            return;
                        }
                    }
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        });
        let connection = timeout(WAIT, connection_receiver.recv())
            .await
            .expect("connecting should not take long")
            .expect("the client thread should hand over the connection");
        SlowClient {
            messages,
            credits,
            connection,
        }
    }

    /// Lets the client read `count` more messages.
    async fn read_more(&self, count: usize) {
        for _ in 0..count {
            self.credits
                .send(())
                .await
                .expect("the client should still be reading");
        }
    }

    fn hang_up(self) {
        let _ = self.connection.shutdown(std::net::Shutdown::Both);
    }
}

#[async_std::test]
async fn test_job_reaches_a_connected_client() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    let warmup = unique_name("warmup");

    // Make sure the client is subscribed before the job under test is sent.
    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;
    let client = connect_subscribed(addr).await;

    let job = real_block_job(&pool);
    sender.send(job.clone()).await.unwrap();

    let message = client.next_message().await;
    // The message is exactly the JSON form of a JobUpdateJson. The web page in
    // www/index.html reads most of these fields, but not header_version,
    // header_time and header_bits.
    assert_eq!(
        message,
        serde_json::to_value(JobUpdateJson::from(job)).unwrap()
    );
    for field in [
        "pool_name",
        "prev_hash",
        "coinbase_tag",
        "height",
        "coinbase_sum",
        "job_timestamp",
        "header_version",
        "header_time",
        "header_bits",
        "merkle_branches",
        "clean_jobs",
    ] {
        assert!(
            message.get(field).is_some(),
            "the message is missing the field {}",
            field
        );
    }
    assert_eq!(message["pool_name"], Value::from(pool.as_str()));
    assert_eq!(message["prev_hash"], PREV_HASH_DISPLAYED);
    assert_eq!(message["coinbase_tag"], COINBASE_TAG);
    assert_eq!(message["height"], BLOCK_HEIGHT);
    assert_eq!(message["coinbase_sum"], COINBASE_VALUE);
    assert_eq!(message["header_version"], HEADER_VERSION);
    assert_eq!(message["header_bits"], HEADER_BITS);
    assert_eq!(message["header_time"], HEADER_TIME);
    assert_eq!(message["clean_jobs"], true);
    assert_eq!(
        message["merkle_branches"],
        serde_json::json!([MERKLE_BRANCH[0], MERKLE_BRANCH[1]])
    );
    // The job was sent once, so it should not arrive a second time.
    client.assert_quiet().await;
}

#[async_std::test]
async fn test_new_client_gets_the_latest_job_of_every_pool() {
    let (addr, sender) = start_server();
    let pool_a = unique_name("pool-a");
    let pool_b = unique_name("pool-b");

    // Two jobs by the same pool. Only the newer one should be kept.
    let mut old_job = real_block_job(&pool_a);
    old_job.timestamp = old_job.timestamp - chrono::TimeDelta::seconds(60);
    sender.send(old_job).await.unwrap();
    let new_job = real_block_job(&pool_a);
    sender.send(new_job.clone()).await.unwrap();
    let job_b = real_block_job(&pool_b);
    sender.send(job_b.clone()).await.unwrap();

    // The server reads the jobs one after the other, so once the one sent
    // last is known, all of them are. Only then does the client under test
    // connect: a client that connects in between gets the jobs still coming
    // in as new jobs, and may get both jobs by the first pool that way. This
    // test is about the jobs a new client gets, so it keeps clear of that.
    wait_until_known(addr, &pool_b).await;
    let mut snapshot = job_snapshot(addr).await;
    snapshot.sort_by_key(|job| job["pool_name"].as_str().unwrap_or_default().to_string());

    assert_eq!(
        snapshot.len(),
        2,
        "a new client should get one job per pool, got {:?}",
        snapshot
    );
    assert_eq!(
        snapshot[0],
        serde_json::to_value(JobUpdateJson::from(new_job.clone())).unwrap()
    );
    assert_eq!(
        snapshot[1],
        serde_json::to_value(JobUpdateJson::from(job_b)).unwrap()
    );
    assert_eq!(
        snapshot[0]["job_timestamp"],
        new_job.timestamp.timestamp(),
        "the older job by the same pool should have been replaced"
    );
}

#[async_std::test]
async fn test_a_job_sent_while_nobody_is_connected_arrives_once() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    let next = unique_name("next");

    // Both jobs are sent before any client connects. The server takes them
    // in one after the other, so once the second one has left the channel,
    // the server is completely done with the first one. Nothing here connects
    // to find that out: a client would be one the first job could be sent to.
    sender.send(real_block_job(&pool)).await.unwrap();
    sender.send(real_block_job(&next)).await.unwrap();
    let start = std::time::Instant::now();
    while !sender.is_empty() {
        assert!(
            start.elapsed() < WAIT,
            "the server should take in jobs while no client is connected"
        );
        task::sleep(Duration::from_millis(10)).await;
    }

    // The first job reaches a client that connects now only among the jobs
    // every new client gets. As nobody was connected when it came in, it was
    // not sent out as a new job, too. The server may still be busy with the
    // second job, which then reaches the client either among the jobs every
    // new client gets or as a new job, but never both.
    let client = TestClient::connect(addr).await;
    let messages = client.messages_until_quiet().await;
    for pool in [&pool, &next] {
        let count = messages
            .iter()
            .filter(|job| job["pool_name"] == Value::from(pool.as_str()))
            .count();
        assert_eq!(
            count, 1,
            "the job by '{}' should arrive once, got {:?}",
            pool, messages
        );
    }
}

/// A client that connected while jobs were coming in used to get some of them
/// twice: it was subscribed to the new jobs before it was handed the ones it
/// missed, so a job arriving in between was among both.
#[async_std::test]
async fn test_a_client_connecting_while_jobs_come_in_gets_each_job_once() {
    const JOBS: usize = 300;
    let (addr, sender) = start_server();
    let warmup = unique_name("warmup");
    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;

    // Every job is by a pool of its own, so that a job a client gets twice is
    // easy to tell from two jobs by the same pool. The names sort by the
    // number of the job, which is the order a new client gets the jobs the
    // server knows in, so every client should get the jobs in the order they
    // were sent.
    let pools: Vec<String> = (0..JOBS)
        .map(|i| unique_name(&format!("pool-{:03}", i)))
        .collect();
    let numbers: std::collections::BTreeMap<String, usize> = pools
        .iter()
        .enumerate()
        .map(|(number, pool)| (pool.clone(), number))
        .collect();
    let feeder = {
        let sender = sender.clone();
        let pools = pools.clone();
        task::spawn(async move {
            for pool in &pools {
                sender.send(real_block_job(pool)).await.unwrap();
                task::sleep(Duration::from_millis(2)).await;
            }
        })
    };
    // Clients connect one after the other while the jobs come in.
    let mut clients = Vec::new();
    for _ in 0..20 {
        clients.push(TestClient::connect(addr).await);
        task::sleep(Duration::from_millis(10)).await;
    }
    feeder.await;
    assert_jobs_drain(&sender).await;

    // Every client gets jobs until the last one, or until the server hangs
    // up on it.
    let mut received = Vec::new();
    for client in &clients {
        let mut jobs = Vec::new();
        let mut connected = true;
        loop {
            match timeout(WAIT, client.messages.recv()).await {
                Ok(Ok(msg)) => {
                    let job: Value =
                        serde_json::from_str(&msg).expect("every message should be JSON");
                    let last = job["pool_name"] == Value::from(pools[JOBS - 1].as_str());
                    jobs.push(job);
                    if last {
                        break;
                    }
                }
                Ok(Err(_)) => {
                    connected = false;
                    break;
                }
                Err(_) => panic!(
                    "a client should get the last job or be hung up on, got {:?}",
                    jobs
                ),
            }
        }
        received.push((jobs, connected));
    }
    // Nothing comes after the last job, not even that job a second time.
    task::sleep(QUIET).await;

    for (client, (jobs, connected)) in clients.into_iter().zip(received) {
        let mut later = Vec::new();
        while let Ok(msg) = client.messages.try_recv() {
            later.push(msg);
        }
        assert!(
            later.is_empty(),
            "a client should get nothing after the last job, got {:?}",
            later
        );
        // A client that falls behind is brought up to date: it is sent the
        // latest job of every pool again, from the first job on, and then
        // the new jobs. So the jobs it got come in runs, each from the first
        // job on, without a gap and without one twice, and every run starts
        // with the jobs a new client gets, among them the one that was known
        // before any of the clients connected.
        let got: Vec<usize> = jobs
            .iter()
            .filter_map(|job| numbers.get(job["pool_name"].as_str().unwrap_or_default()))
            .copied()
            .collect();
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for number in got {
            match runs.last_mut() {
                Some(run) if number != 0 => run.push(number),
                _ => runs.push(vec![number]),
            }
        }
        for run in &runs {
            let expected: Vec<usize> = (0..run.len()).collect();
            assert_eq!(
                run, &expected,
                "a client should get every job once and in order, until it falls behind"
            );
        }
        let warmups = jobs
            .iter()
            .filter(|job| job["pool_name"] == Value::from(warmup.as_str()))
            .count();
        assert_eq!(
            warmups,
            runs.len().max(1),
            "a client should get the job known before it connected once per run"
        );
        // A client that keeps falling behind is hung up on, which is the only
        // reason for it to not get them all.
        let last_run = runs.last().map(|run| run.len()).unwrap_or_default();
        assert!(
            last_run == JOBS || !connected,
            "a client that is still connected should get all {} jobs, got {:?}",
            JOBS,
            runs
        );
        client.hang_up();
    }
}

/// Opens the websocket on a connection that is open already and collects the
/// jobs the server sends until it goes quiet. Hands back the websocket, too.
fn open_websocket_and_collect(
    addr: SocketAddr,
    stream: TcpStream,
) -> (WebSocket<TcpStream>, Vec<Value>) {
    // Every wait of this client is bounded, so that a server that stops
    // answering fails a test instead of hanging it.
    stream
        .set_read_timeout(Some(WAIT))
        .expect("a read timeout on the connection");
    let (mut websocket, _) = tungstenite::client(format!("ws://{}", addr), stream)
        .expect("opening the websocket should work");
    websocket
        .get_ref()
        .set_read_timeout(Some(QUIET))
        .expect("a read timeout on the connection");
    let jobs = collect_jobs(&mut websocket);
    (websocket, jobs)
}

/// Collects the jobs the server sends until it goes quiet or hangs up. A
/// server that keeps sending something, pings for example, fails the test
/// instead of keeping it from ever ending.
fn collect_jobs(websocket: &mut WebSocket<TcpStream>) -> Vec<Value> {
    let start = Instant::now();
    let mut jobs = Vec::new();
    while let Ok(message) = websocket.read() {
        if let tungstenite::Message::Text(msg) = message {
            jobs.push(serde_json::from_str(&msg).expect("every message should be JSON"));
        }
        assert!(start.elapsed() < WAIT, "the server should go quiet");
    }
    jobs
}

/// A client used to be subscribed to the new jobs as soon as the server took
/// in its connection, but was handed the jobs the server knows only once it
/// had opened the websocket. A job that came in between was among both.
#[async_std::test]
async fn test_a_job_that_comes_in_while_a_client_connects_arrives_once() {
    let (addr, sender) = start_server();
    let warmup = unique_name("warmup");
    let pool = unique_name("pool");
    sender.send(real_block_job(&warmup)).await.unwrap();

    // A connection that does not open the websocket yet. The server takes in
    // the connections one after the other, so once a client that connected
    // later was served, this one has been taken in, too.
    let stream = TcpStream::connect(addr).expect("connecting should work");
    wait_until_known(addr, &warmup).await;

    // A new client getting the job means the server is done with it.
    sender.send(real_block_job(&pool)).await.unwrap();
    wait_until_known(addr, &pool).await;

    let (_, jobs) = open_websocket_and_collect(addr, stream);
    let count = jobs
        .iter()
        .filter(|job| job["pool_name"] == Value::from(pool.as_str()))
        .count();
    assert_eq!(
        count, 1,
        "the job that came in while the client connected should arrive once, got {:?}",
        jobs
    );
}

/// A client used to be subscribed to the new jobs as soon as the server took
/// in its connection. The server keeps only so many new jobs for a client
/// that has not been sent them yet, so when more came in while the client was
/// still opening the websocket, like at a new block, the client fell behind
/// before it was sent a single one and was hung up on.
#[async_std::test]
async fn test_jobs_that_come_in_while_a_client_connects_all_arrive() {
    let (addr, sender) = start_server();
    let warmup = unique_name("warmup");
    sender.send(real_block_job(&warmup)).await.unwrap();

    // A connection that does not open the websocket yet, taken in by the
    // server like in the test above.
    let stream = TcpStream::connect(addr).expect("connecting should work");
    wait_until_known(addr, &warmup).await;

    // More jobs than the server keeps for a client that falls behind, all by
    // different pools, like when a new block was found.
    let pools: Vec<String> = (0..JOB_QUEUE_CAPACITY + 20)
        .map(|i| unique_name(&format!("pool-{}", i)))
        .collect();
    for pool in &pools {
        sender.send(real_block_job(pool)).await.unwrap();
    }
    wait_until_known(addr, &pools[pools.len() - 1]).await;

    let (mut websocket, jobs) = open_websocket_and_collect(addr, stream);
    for pool in &pools {
        let count = jobs
            .iter()
            .filter(|job| job["pool_name"] == Value::from(pool.as_str()))
            .count();
        assert_eq!(
            count, 1,
            "the job by '{}' should arrive once, got {:?}",
            pool, jobs
        );
    }

    // And the client is still served.
    let next = unique_name("next");
    sender.send(real_block_job(&next)).await.unwrap();
    let start = Instant::now();
    loop {
        let jobs = collect_jobs(&mut websocket);
        if jobs
            .iter()
            .any(|job| job["pool_name"] == Value::from(next.as_str()))
        {
            break;
        }
        assert!(
            start.elapsed() < WAIT,
            "the client should still be served, got {:?}",
            jobs
        );
    }
}

#[async_std::test]
async fn test_two_clients_both_get_a_new_job() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    let warmup = unique_name("warmup");

    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;
    let first = connect_subscribed(addr).await;
    let second = connect_subscribed(addr).await;

    sender.send(real_block_job(&pool)).await.unwrap();

    assert_eq!(
        first.next_message().await["pool_name"],
        Value::from(pool.as_str())
    );
    assert_eq!(
        second.next_message().await["pool_name"],
        Value::from(pool.as_str())
    );
}

#[async_std::test]
async fn test_a_leaving_client_does_not_stop_the_others() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    let warmup = unique_name("warmup");

    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;
    let leaving = connect_subscribed(addr).await;
    let staying = connect_subscribed(addr).await;

    leaving.hang_up();

    // The server only notices the closed connection while sending, so send
    // two jobs: the first one runs into the closed connection, the second one
    // shows that this did not take the server down with it.
    for _ in 0..2 {
        sender.send(real_block_job(&pool)).await.unwrap();
        assert_eq!(
            staying.next_message().await["pool_name"],
            Value::from(pool.as_str())
        );
    }

    // New clients are still served, too.
    let joining = connect_subscribed(addr).await;
    sender.send(real_block_job(&pool)).await.unwrap();
    assert_eq!(
        joining.next_message().await["pool_name"],
        Value::from(pool.as_str())
    );
}

/// An address that is already taken is the usual reason the server cannot
/// start - another copy of the tool is running, for example. The task says so
/// instead of looking like a server that is up.
#[async_std::test]
async fn test_an_address_in_use_is_reported() {
    let taken = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
    let addr = taken.local_addr().expect("the port that was picked");
    let (_sender, receiver) = async_channel::unbounded();

    let error = timeout(WAIT, websocket_sender_task(receiver, &addr.to_string()))
        .await
        .expect("an address that is in use should be reported right away")
        .expect_err("the address is taken, so the server cannot start");

    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}

/// On an address it can use, the task serves the jobs: a client connecting
/// there gets them.
#[async_std::test]
async fn test_the_server_listens_on_the_address_it_is_given() {
    // A port the operating system has just handed out is free, so the server
    // can take it over. Something else on the machine can grab it in between,
    // which is not what this test is about, so try again with another port
    // when that happens.
    let mut attempts_left = 5;
    let (addr, pool, mut server) = loop {
        attempts_left -= 1;
        let addr = {
            let free = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
            free.local_addr().expect("the port that was picked")
        };
        let pool = unique_name("pool");
        let (sender, receiver) = async_channel::unbounded();
        sender.send(real_block_job(&pool)).await.unwrap();
        let mut server =
            task::spawn(async move { websocket_sender_task(receiver, &addr.to_string()).await });

        // Binding happens in the task, so the address takes a moment to answer.
        let start = Instant::now();
        let mut listening = false;
        while start.elapsed() < WAIT {
            if TcpStream::connect(addr).is_ok() {
                listening = true;
                break;
            }
            // The task only returns when it could not use the address, which
            // means we lost the port to somebody else.
            if let Ok(result) = timeout(Duration::from_millis(20), &mut server).await {
                let e = result.expect_err("the task only returns on an error");
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::AddrInUse,
                    "a port we were just given should only fail by being taken: {}",
                    e
                );
                break;
            }
        }
        if listening {
            break (addr, pool, server);
        }
        assert!(
            attempts_left > 0,
            "the server never got a port it could listen on"
        );
    };

    let snapshot = wait_until_known(addr, &pool).await;
    assert!(
        snapshot
            .iter()
            .any(|job| job["pool_name"] == Value::from(pool.as_str())),
        "a client on {} should get the job of '{}'",
        addr,
        pool
    );
    // Serving the clients is all the task does, so it keeps running.
    assert!(
        timeout(QUIET, &mut server).await.is_err(),
        "the server should still be running"
    );
}

#[async_std::test]
async fn test_closed_job_channel_does_not_crash_the_server() {
    let panics_before = count_panics();
    let (addr, sender) = start_server();
    let warmup = unique_name("warmup");

    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;

    let client = connect_subscribed(addr).await;

    // Nobody sends jobs anymore, for example because the main task stopped.
    drop(sender);

    // The task that reads the jobs ends over the closed channel, by panicking
    // or by returning, and only then are the connected clients let go. So
    // once this client is disconnected, a panic would have happened already.
    // This is the part of the test that tells the two apart.
    client.wait_until_disconnected().await;
    assert_eq!(
        count_panics(),
        panics_before,
        "the closed job channel should not have made a task panic"
    );

    // Apart from that, the clients see the same with and without a panic: a
    // new client still gets the jobs the server knows and is then let go.
    let snapshot = job_snapshot(addr).await;
    assert_eq!(
        snapshot.len(),
        1,
        "a new client should still get the known job, got {:?}",
        snapshot
    );
    assert_eq!(snapshot[0]["pool_name"], Value::from(warmup.as_str()));
}

/// Connects a client that says how the connection ended: with the server
/// closing the websocket, or with the connection simply going away. It sends
/// "connected" as soon as it is through the handshake, so a test can wait for
/// it to be there before it makes the server close the connection.
async fn connect_and_report_the_end(addr: SocketAddr) -> async_channel::Receiver<String> {
    let (sender, reports) = async_channel::bounded(2);
    std::thread::spawn(move || {
        let (mut websocket, _) = match tungstenite::connect(format!("ws://{}", addr)) {
            Ok(connected) => connected,
            Err(e) => panic!("the client should be able to connect to {}: {}", addr, e),
        };
        if sender.send_blocking("connected".to_string()).is_err() {
            return;
        }
        loop {
            let report = match websocket.read() {
                Ok(tungstenite::Message::Close(_)) => "closed".to_string(),
                Ok(_) => continue,
                Err(e) => format!("the connection went away: {}", e),
            };
            let _ = sender.send_blocking(report);
            return;
        }
    });
    reports
}

/// A websocket is closed by saying so, and a client that is only left with a
/// connection that stopped answering cannot tell a server that is done from
/// one that broke. So the server says goodbye before it goes.
#[async_std::test]
async fn test_a_client_is_told_that_the_server_is_done() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    sender.send(real_block_job(&pool)).await.unwrap();
    wait_until_known(addr, &pool).await;

    let reports = connect_and_report_the_end(addr).await;
    assert_eq!(
        timeout(WAIT, reports.recv())
            .await
            .expect("the client should connect")
            .expect("the client should report that it is connected"),
        "connected"
    );

    // Nobody sends jobs anymore, so the server is done with its clients.
    drop(sender);

    assert_eq!(
        timeout(WAIT, reports.recv())
            .await
            .expect("the server should end the connection")
            .expect("the client should report how the connection ended"),
        "closed",
        "the server should close the websocket instead of letting the connection go"
    );
}

/// A client that opens a websocket and then stops reading used to stop the
/// whole server: the jobs it was sent piled up in the connection, the sending
/// blocked, and the lock on the recent jobs it held while sending kept the
/// server from reading any new job.
#[async_std::test]
async fn test_a_client_that_stops_reading_does_not_stop_the_jobs() {
    let (addr, sender) = start_server();

    // The server has to know jobs before the client connects, because those
    // are what it sends right away. There have to be enough of them to fill
    // up the connection of a client that does not read.
    let big_pools: Vec<String> = (0..6).map(|i| unique_name(&format!("big-{}", i))).collect();
    for pool in &big_pools {
        sender
            .send(big_block_job(pool, ENOUGH_TO_BLOCK / big_pools.len()))
            .await
            .unwrap();
    }
    assert_jobs_drain(&sender).await;

    // The client opens the websocket, reads one of the jobs it gets right
    // away and then stops reading.
    let client = SlowClient::connect(addr).await;
    client.read_more(1).await;
    timeout(WAIT, client.messages.recv())
        .await
        .expect("the client should get the jobs the server knows")
        .expect("the client should still be connected");
    // Give the server the time to run into the full connection.
    task::sleep(Duration::from_millis(500)).await;

    // The jobs coming in still reach the server.
    let pool = unique_name("pool");
    for _ in 0..5 {
        sender.send(real_block_job(&pool)).await.unwrap();
    }
    assert_jobs_drain(&sender).await;

    client.hang_up();
}

/// Connections that only take up a TCP socket and never say anything used to
/// bring the whole server to a halt: opening the websocket on them blocked a
/// thread the async tasks run on, and there are only so many of those.
#[async_std::test]
async fn test_quiet_connections_do_not_starve_the_server() {
    let (addr, sender) = start_server();
    let pool = unique_name("pool");

    // More quiet connections than there are threads to run the async tasks
    // on, so that a server that waits for them on those threads has none
    // left. On a machine with a great many cores, stay below the limit on
    // the clients served at the same time, so that there is a place left for
    // the real client below.
    let quiet_connections = (2 * std::thread::available_parallelism()
        .map(|threads| threads.get())
        .unwrap_or(4))
    .max(8)
    .min(MAX_CLIENT_CONNECTIONS - 8);
    let quiet: Vec<TcpStream> = (0..quiet_connections)
        .map(|_| TcpStream::connect(addr).expect("connecting should work"))
        .collect();
    // Give the server the time to take all of them on.
    task::sleep(Duration::from_millis(500)).await;

    // The server still reads the jobs coming in ...
    sender.send(real_block_job(&pool)).await.unwrap();
    assert_jobs_drain(&sender).await;

    // ... and a real client still gets them.
    let snapshot = wait_until_known(addr, &pool).await;
    assert!(
        snapshot
            .iter()
            .any(|job| job["pool_name"] == Value::from(pool.as_str())),
        "a client should still get the job of '{}', got {:?}",
        pool,
        snapshot
    );

    for connection in quiet {
        let _ = connection.shutdown(std::net::Shutdown::Both);
    }
}

/// Handing a job on while holding the lock would stop the server for good if
/// it waited: with the last client going away just then, it would wait for a
/// client to be subscribed again, but a client can only be subscribed once
/// the lock is let go of. No job would be read anymore and no client served.
#[async_std::test]
async fn test_clients_coming_and_going_do_not_stop_the_server() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (addr, sender) = start_server();
    let pool = unique_name("pool");
    let job = real_block_job(&pool);
    sender.send(job.clone()).await.unwrap();
    wait_until_known(addr, &pool).await;

    // Clients that open the websocket and hang up right away, over and over,
    // so that time and again the last client goes away while a job is handed
    // on.
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let churners: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    // Bounded waits, so that a server that stopped serving
                    // fails the test instead of hanging it.
                    let Ok(stream) = TcpStream::connect(addr) else {
                        continue;
                    };
                    if stream.set_read_timeout(Some(WAIT)).is_err() {
                        continue;
                    }
                    let _ = tungstenite::client(format!("ws://{}", addr), stream);
                }
            })
        })
        .collect();
    // Jobs keep coming in all the while.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        while sender.len() < 100 {
            sender.send(job.clone()).await.unwrap();
        }
        task::sleep(Duration::from_millis(1)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for churner in churners {
        churner.join().expect("the clients should not panic");
    }

    // The server still reads the jobs ...
    assert_jobs_drain(&sender).await;
    // ... and serves new clients.
    let next = unique_name("next");
    sender.send(real_block_job(&next)).await.unwrap();
    wait_until_known(addr, &next).await;
}

impl SlowClient {
    /// The next message the client read, parsed as JSON.
    async fn next_message(&self) -> Value {
        let msg = timeout(WAIT, self.messages.recv())
            .await
            .expect("the client should receive a message")
            .expect("the client should still be connected");
        serde_json::from_str(&msg).expect("every message should be JSON")
    }

    /// Waits until the server has begun to send the client something it has
    /// not read yet.
    fn wait_until_sent_something(&self) {
        self.connection
            .set_read_timeout(Some(WAIT))
            .expect("a read timeout on the connection");
        match self.connection.peek(&mut [0u8; 1]) {
            Ok(read) if read > 0 => (),
            other => panic!(
                "the server should send the client something, got {:?}",
                other
            ),
        }
    }
}

/// A client that did not keep up used to be hung up on. Only carrying on with
/// the jobs coming next would not do either: a pool whose newest job the
/// client missed would keep showing an older one on the page until that pool
/// sends again, at a new block one with the old block height. So the client
/// is sent the latest job of every pool again.
#[async_std::test]
async fn test_a_client_that_fell_behind_is_brought_up_to_date() {
    let (addr, sender) = start_server();
    let big = unique_name("big");
    let marker = unique_name("marker");
    let pools: Vec<String> = (0..JOB_QUEUE_CAPACITY + 20)
        .map(|i| unique_name(&format!("pool-{}", i)))
        .collect();

    // Every pool has sent a job before the client connects, and the client
    // gets them all, the way the page shows them: the latest job by pool.
    for pool in &pools {
        sender.send(real_block_job(pool)).await.unwrap();
    }
    wait_until_known(addr, &pools[pools.len() - 1]).await;
    let client = SlowClient::connect(addr).await;
    client.read_more(pools.len()).await;
    let mut page = std::collections::BTreeMap::new();
    for _ in 0..pools.len() {
        let job = client.next_message().await;
        page.insert(
            job["pool_name"].as_str().unwrap_or_default().to_string(),
            job,
        );
    }

    // The client stops reading. A job too big to be sent to it in one go
    // blocks the sending, so the jobs coming in once the server is at it pile
    // up for the client. A small job by the same pool follows, so that the
    // big one is not among the latest jobs anymore.
    sender
        .send(big_block_job(&big, ENOUGH_TO_BLOCK))
        .await
        .unwrap();
    client.wait_until_sent_something();
    sender.send(real_block_job(&big)).await.unwrap();
    // Then every pool sends a newer job, like at a new block. They are more
    // than the server keeps for a client, so some are thrown away.
    let mut newer = real_block_job(&pools[0]);
    newer.timestamp = newer.timestamp + chrono::TimeDelta::seconds(60);
    for pool in &pools {
        let mut job = newer.clone();
        job.pool.name = pool.clone();
        sender.send(job).await.unwrap();
    }
    // A new client getting the job sent last means the server is done with
    // all of them.
    sender.send(real_block_job(&marker)).await.unwrap();
    wait_until_known(addr, &marker).await;

    // The client reads again, everything it is sent, until it shows the
    // newer job of every pool and the job sent last. Reading the big job
    // takes a while.
    let up_to_date = |page: &std::collections::BTreeMap<String, Value>| {
        page.contains_key(&marker)
            && pools
                .iter()
                .all(|pool| page[pool]["job_timestamp"] == Value::from(newer.timestamp.timestamp()))
    };
    client.read_more(1000).await;
    let deadline = Instant::now() + 2 * WAIT;
    while !up_to_date(&page) {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(msg)) = timeout(left, client.messages.recv()).await else {
            break;
        };
        let job: Value = serde_json::from_str(&msg).expect("every message should be JSON");
        page.insert(
            job["pool_name"].as_str().unwrap_or_default().to_string(),
            job,
        );
    }

    // It is still connected and shows the newer job of every pool.
    for pool in &pools {
        assert_eq!(
            page[pool]["job_timestamp"],
            Value::from(newer.timestamp.timestamp()),
            "the client should show the newer job by '{}'",
            pool
        );
    }
    assert!(
        page.contains_key(&marker),
        "the client should have got the job sent last"
    );

    // And it is still served: the jobs that come in from now on reach it.
    let after = unique_name("after");
    sender.send(real_block_job(&after)).await.unwrap();
    while client.next_message().await["pool_name"] != Value::from(after.as_str()) {}
    client.hang_up();
}

/// A client that falls behind before it was sent a single new job since it
/// was brought up to date cannot keep up. It is hung up on instead of being
/// brought up to date over and over.
#[async_std::test]
async fn test_a_client_that_cannot_keep_up_is_hung_up_on() {
    let (addr, sender) = start_server();
    let warmup = unique_name("warmup");
    let big = unique_name("big");
    let filler = unique_name("filler");

    sender.send(real_block_job(&warmup)).await.unwrap();
    wait_until_known(addr, &warmup).await;
    let client = SlowClient::connect(addr).await;
    client.read_more(1).await;
    client.next_message().await;

    // The client falls behind a first time: it does not read, a big job
    // blocks the sending, and more jobs than the server keeps for a client
    // come in meanwhile.
    sender
        .send(big_block_job(&big, ENOUGH_TO_BLOCK))
        .await
        .unwrap();
    client.wait_until_sent_something();
    for _ in 0..JOB_QUEUE_CAPACITY + 5 {
        sender.send(real_block_job(&filler)).await.unwrap();
    }
    assert_jobs_drain(&sender).await;

    // The client reads the big job, and the server goes on to bring it up to
    // date. The latest jobs include the big one again, so the sending blocks
    // again. It has begun once there is something to read on the connection.
    client.read_more(1).await;
    assert_eq!(
        client.next_message().await["pool_name"],
        Value::from(big.as_str())
    );
    client.wait_until_sent_something();

    // More jobs than the server keeps for a client come in before the client
    // got a single new one.
    for _ in 0..JOB_QUEUE_CAPACITY + 5 {
        sender.send(real_block_job(&filler)).await.unwrap();
    }
    assert_jobs_drain(&sender).await;

    // Once the client has read what it was being sent, it is hung up on.
    // Reading the big job again takes a while.
    client.read_more(1000).await;
    let start = Instant::now();
    loop {
        match timeout(WAIT, client.messages.recv()).await {
            Ok(Ok(_)) if start.elapsed() < 2 * WAIT => continue,
            Ok(Err(_)) => break,
            _ => panic!("the server should hang up on a client that cannot keep up"),
        }
    }
}

/// Connects a real client and returns the jobs the server sends it right
/// away, or nothing at all when the server did not serve it.
fn served_jobs(addr: SocketAddr) -> Option<Vec<Value>> {
    let stream = TcpStream::connect(addr).expect("connecting should work");
    // Every wait of this client is bounded, so that a server that stops
    // answering fails a test instead of hanging it.
    stream
        .set_read_timeout(Some(WAIT))
        .expect("a read timeout on the connection");
    let (mut websocket, _) = tungstenite::client(format!("ws://{}", addr), stream).ok()?;
    websocket
        .get_ref()
        .set_read_timeout(Some(QUIET))
        .expect("a read timeout on the connection");
    let start = Instant::now();
    let mut jobs = Vec::new();
    while let Ok(message) = websocket.read() {
        if let tungstenite::Message::Text(msg) = message {
            jobs.push(serde_json::from_str(&msg).expect("every message should be JSON"));
        }
        // A server that keeps sending something, pings for example, fails
        // the test instead of keeping it from ever ending.
        assert!(start.elapsed() < WAIT, "the server should go quiet");
    }
    Some(jobs)
}

/// Every client takes up a thread and a file descriptor, so only so many of
/// them are served at the same time. Without a limit, opening connections is
/// enough to use up both.
#[async_std::test]
async fn test_only_so_many_clients_are_served_at_once() {
    const LIMIT: usize = 4;
    let listener = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
    let addr = listener.local_addr().expect("the port that was picked");
    let (sender, receiver) = async_channel::unbounded();
    task::spawn(websocket_sender_task_with_listener_and_limit(
        receiver, listener, LIMIT,
    ));
    let pool = unique_name("pool");
    sender.send(real_block_job(&pool)).await.unwrap();

    // Connections that take up a place each. They are counted from the
    // moment the server takes them on, before the websocket is even open.
    let taken: Vec<TcpStream> = (0..LIMIT)
        .map(|_| TcpStream::connect(addr).expect("connecting should work"))
        .collect();

    // Once the limit is reached, a new client is hung up on right away.
    let start = Instant::now();
    while served_jobs(addr).is_some() {
        assert!(
            start.elapsed() < WAIT,
            "the server should hang up on a client over the limit of {}",
            LIMIT
        );
    }

    // And once the connections are gone, clients are served again.
    drop(taken);
    let start = Instant::now();
    loop {
        if let Some(jobs) = served_jobs(addr) {
            if jobs
                .iter()
                .any(|job| job["pool_name"] == Value::from(pool.as_str()))
            {
                break;
            }
        }
        assert!(
            start.elapsed() < WAIT,
            "the server should serve a client again once a place is free"
        );
    }
}
