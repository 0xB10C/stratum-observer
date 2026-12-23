//! Tests for the websocket server that sends jobs to the connected clients.

mod common;

use async_std::future::timeout;
use async_std::task;
use common::*;
use serde_json::Value;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;
use stratum_observer::types::{JobUpdate, JobUpdateJson};
use stratum_observer::websocket::websocket_sender_task_with_listener;
use tungstenite::stream::MaybeTlsStream;

/// How long a test waits for something that should happen right away.
const WAIT: Duration = Duration::from_secs(5);
/// How long a test waits to be sure that nothing else arrives.
const QUIET: Duration = Duration::from_millis(250);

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

    /// All messages the server sent until it went quiet.
    async fn messages_until_quiet(&self) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(Ok(msg)) = timeout(QUIET, self.messages.recv()).await {
            messages.push(serde_json::from_str(&msg).expect("every message should be JSON"));
        }
        messages
    }

    fn hang_up(self) {
        let _ = self.connection.shutdown(std::net::Shutdown::Both);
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
    // connect: a client that connects while a job is still being handled can
    // get that job twice, once among the jobs every new client gets and once
    // as a new job. This test is about the jobs a new client gets, so it
    // keeps clear of that.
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
