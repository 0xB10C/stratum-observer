//! A fake stratum pool to run the client against.
//!
//! It listens on a loopback port, answers the handshake the way a real pool
//! does and then pushes a difficulty and a job. Everything the client sent is
//! handed to the test, so it can check what the client said and in which
//! order, and [FakePool::send] lets a test push any line it likes to the
//! client - including lines no real pool would send. Connections are served
//! one after another, so a test can let a client give up and check that the
//! next one is served as well.

#![allow(dead_code)]

use async_channel::{unbounded, Receiver, Sender};
use async_std::io::BufReader;
use async_std::net::{Shutdown, TcpListener, TcpStream};
use async_std::prelude::*;
use async_std::sync::{Arc, Mutex};
use async_std::task;
use std::time::Duration;
use sv1_api::json_rpc;

/// The extranonce1 the fake pool hands out when a client subscribes.
pub const EXTRANONCE1: &str = "f11f9113";
/// The size of the extranonce2 the fake pool expects a client to pick.
pub const EXTRANONCE2_SIZE: usize = 4;
/// The subscription id the fake pool hands out.
pub const SUBSCRIPTION_ID: &str = "abc";

/// The job the fake pool sends. The previous block hash, version, bits and
/// time are those of mainnet block 856740; the merkle branch is made up. The
/// coinbase parts come from the coinbase of block 856740 in its segwit
/// serialization, marker, flag and witness included, where a real pool sends
/// the legacy one. Put together with the extranonce1 above and four zero bytes
/// of extranonce2, they give that coinbase with four bytes of its input script
/// set to zero.
pub const JOB_ID: &str = "6a1f2f3c";
/// The hash of block 856739, in the byte order stratum sends it in.
pub const PREV_HASH: &str = "9fd65203a7a1642aa5516c3cf2cd81fc6204ab560002c64b0000000000000000";
pub const HEADER_VERSION: u32 = 0x21048000;
pub const HEADER_BITS: u32 = 0x17031abe;
pub const HEADER_TIME: u32 = 0x66bca309;
pub const MERKLE_BRANCH: [&str; 2] = [
    "00112233445566778899aabbccddeeff0f1e2d3c4b5a69788796a5b4c3d2e1f0",
    "1a2b3c4d5e6f708192a3b4c5d6e7f8090a1b2c3d4e5f60718293a4b5c6d7e8f9",
];
/// The height block 856740 was mined at, as its coinbase states it.
pub const COINBASE_HEIGHT: u32 = 856740;
/// The tag the miner of block 856740 put into its coinbase.
pub const COINBASE_TAG: &str = "f| MARA Pool | Made in USA  | (v031924)<9";
/// What the coinbase of block 856740 pays out, in satoshi.
pub const COINBASE_VALUE: u64 = 316990004;
pub const COINBASE_OUTPUT_COUNT: i32 = 2;

const COINBASE_1: &str = "010000000001010000000000000000000000000000000000000000000000000000000000000000ffffffff5503a4120d04b5a2bc667c204d41524120506f6f6c207c204d61646520696e2055534120f09f87baf09f87b8207c202876303331393234293c39dbd326a3c601527b7112d4";
const COINBASE_2: &str = "0000000000ffffffffffffffff0234e2e412000000001976a9142fc701e2049ee4957b07134b6c1d771dd5a96b2188ac0000000000000000266a24aa21a9edd611b073de70673be0fb5a77d929872ad76c718b73c314ad7e8d6e6c71c7712301200000000000000000000000000000000000000000000000000000000000000000aff4fb79";

/// The difficulty the fake pool asks for before it sends the job.
pub const DIFFICULTY: f64 = 1024.0;

/// What the fake pool does with the `mining.configure` a client sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Configure {
    /// Answer it with an empty result, the way a pool that has nothing to
    /// configure does.
    Answer,
    /// Say nothing at all. `mining.configure` is optional and some pools
    /// simply ignore it.
    Ignore,
}

/// How the fake pool behaves once a client has connected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Behaviour {
    /// Speak stratum: answer the handshake, then send a difficulty and a job.
    Stratum(Configure),
    /// Speak stratum and then close the connection once the client is
    /// authorized and has had its first job.
    CloseAfterHandshake,
    /// Close the connection again right after accepting it.
    CloseImmediately,
    /// Answer the configure, but never the subscribe: a pool that leaves a
    /// client waiting for the extranonce it needs to read jobs.
    NeverAnswerSubscribe,
    /// Answer the subscribe first and the configure right after it, together.
    /// The rest of the handshake is answered as [Behaviour::Stratum] does.
    AnswerSubscribeFirst,
    /// Answer the subscribe with the given result value instead of the one a
    /// real pool sends, so a test can hand a client an answer it can not use.
    /// The rest of the handshake is answered as [Behaviour::Stratum] does.
    SubscribeResult(String),
    /// Answer the authorize with the given response fields - `"result":false`
    /// or an error object - instead of accepting it. A pool that will not have
    /// us never sends us a job.
    RefuseAuthorize(String),
}

pub struct FakePool {
    /// The address the pool listens on.
    pub address: String,
    /// Every line the pool read from a client, in the order they arrived.
    pub requests: Receiver<String>,
    /// Gets a message every time a client closed its end of a connection.
    pub client_gone: Receiver<()>,
    /// Lines for the pool to send to the client it is serving. Each one needs
    /// its own newline at the end - [FakePool::send] adds it.
    pub to_client: Sender<String>,
}

impl FakePool {
    /// Starts a pool on a loopback port. It serves one connection at a time
    /// and takes the next one once the client has hung up.
    pub async fn start(behaviour: Behaviour) -> FakePool {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the fake pool should be able to listen on a loopback port");
        let address = listener
            .local_addr()
            .expect("the fake pool should have an address")
            .to_string();
        let (request_sender, requests) = unbounded();
        let (gone_sender, client_gone) = unbounded();
        let (to_client, outgoing) = unbounded::<String>();
        let answer_sender = to_client.clone();

        // The connection the pool is serving right now. Everything the pool
        // sends goes through one task, so the client sees the lines in the
        // order they were queued, whichever connection it is on.
        let serving: Arc<Mutex<Option<Arc<TcpStream>>>> = Arc::new(Mutex::new(None));
        let close_after_handshake = behaviour == Behaviour::CloseAfterHandshake;

        let writing = serving.clone();
        task::spawn(async move {
            while let Ok(line) = outgoing.recv().await {
                // Wait for a connection to write to: lines can be queued
                // before a client is there to read them.
                let stream = loop {
                    if let Some(stream) = writing.lock().await.clone() {
                        break stream;
                    }
                    task::sleep(Duration::from_millis(10)).await;
                };
                if (&*stream).write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            // Nothing left to send and nothing more coming, so the pool hangs
            // up - once the client has everything that was queued for it.
            if let Some(stream) = writing.lock().await.clone() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        });

        task::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => break,
                };
                let stream = Arc::new(stream);
                *serving.lock().await = Some(stream.clone());

                if behaviour == Behaviour::CloseImmediately {
                    let _ = stream.shutdown(Shutdown::Both);
                    *serving.lock().await = None;
                    if gone_sender.send(()).await.is_err() {
                        break;
                    }
                    continue;
                }

                let mut lines = BufReader::new(&*stream).lines();
                while let Some(line) = lines.next().await {
                    let line = match line {
                        Ok(line) => line,
                        Err(_) => break,
                    };
                    if request_sender.send(line.clone()).await.is_err() {
                        break;
                    }
                    let request: json_rpc::StandardRequest = match serde_json::from_str(&line) {
                        Ok(request) => request,
                        Err(_) => continue,
                    };
                    for answer in answers(&request, &behaviour) {
                        if answer_sender.send(answer).await.is_err() {
                            break;
                        }
                    }
                    if close_after_handshake && request.method == "mining.authorize" {
                        // Closing the channel lets the writer send what is
                        // still queued for the client and hang up afterwards.
                        answer_sender.close();
                    }
                }
                *serving.lock().await = None;
                if gone_sender.send(()).await.is_err() {
                    break;
                }
            }
        });

        FakePool {
            address,
            requests,
            client_gone,
            to_client,
        }
    }

    /// Sends a line to the client the pool is serving. The newline at the end
    /// is added here.
    pub async fn send(&self, line: &str) {
        self.to_client
            .send(format!("{}\n", line))
            .await
            .expect("the fake pool should be able to send to the client");
    }

    /// Sends a line without the newline that ends it, the way a pool that
    /// hangs up in the middle of a line leaves it.
    pub async fn send_without_newline(&self, line: &str) {
        self.to_client
            .send(line.to_string())
            .await
            .expect("the fake pool should be able to send to the client");
    }

    /// Hangs up on the client once everything queued for it has been sent.
    /// Nothing can be sent afterwards.
    pub fn hang_up(&self) {
        self.to_client.close();
    }
}

/// What the pool answers a request with. A request it does not know gets no
/// answer at all.
fn answers(request: &json_rpc::StandardRequest, behaviour: &Behaviour) -> Vec<String> {
    let id = request.id;
    let configure = match behaviour {
        Behaviour::Stratum(configure) => *configure,
        // The configure is answered along with the subscribe.
        Behaviour::AnswerSubscribeFirst => Configure::Ignore,
        _ => Configure::Answer,
    };
    match request.method.as_str() {
        "mining.configure" => match configure {
            Configure::Answer => vec![line_of(&format!(
                r#"{{"id":{},"error":null,"result":{{}}}}"#,
                id
            ))],
            Configure::Ignore => vec![],
        },
        "mining.subscribe" => match behaviour {
            Behaviour::NeverAnswerSubscribe => vec![],
            // A client sends the configure right before the subscribe, so
            // the configure has the id before this one.
            Behaviour::AnswerSubscribeFirst => vec![
                line_of(&subscribe_response(
                    id,
                    EXTRANONCE1,
                    &EXTRANONCE2_SIZE.to_string(),
                )),
                line_of(&format!(
                    r#"{{"id":{},"error":null,"result":{{}}}}"#,
                    id.saturating_sub(1)
                )),
            ],
            Behaviour::SubscribeResult(result) => vec![line_of(&format!(
                r#"{{"id":{},"error":null,"result":{}}}"#,
                id, result
            ))],
            _ => vec![line_of(&subscribe_response(
                id,
                EXTRANONCE1,
                &EXTRANONCE2_SIZE.to_string(),
            ))],
        },
        // Once the client is authorized, it gets a difficulty and a job.
        "mining.authorize" => match behaviour {
            Behaviour::RefuseAuthorize(response) => {
                vec![line_of(&format!(r#"{{"id":{},{}}}"#, id, response))]
            }
            _ => vec![
                line_of(&format!(r#"{{"id":{},"error":null,"result":true}}"#, id)),
                line_of(&set_difficulty(DIFFICULTY)),
                line_of(&notify()),
            ],
        },
        _ => vec![],
    }
}

fn line_of(message: &str) -> String {
    format!("{}\n", message)
}

/// The answer to a `mining.subscribe`: the subscriptions, the extranonce1 the
/// pool hands out and the size it expects the extranonce2 to have. The size
/// goes in as it is written, so a test can put a number in it that no pool
/// would ask for.
pub fn subscribe_response(id: u64, extranonce1: &str, extranonce2_size: &str) -> String {
    format!(
        r#"{{"id":{},"error":null,"result":[[["mining.notify","{}"]],"{}",{}]}}"#,
        id, SUBSCRIPTION_ID, extranonce1, extranonce2_size
    )
}

/// A `mining.set_difficulty` as a pool sends it.
pub fn set_difficulty(value: f64) -> String {
    format!(
        r#"{{"id":null,"method":"mining.set_difficulty","params":[{}]}}"#,
        value
    )
}

/// A `mining.set_extranonce`, which a pool sends when it hands out a new
/// extranonce1 in the middle of a session. The size goes in as it is written,
/// so a test can put a number in it that no pool would ask for.
pub fn set_extranonce(extranonce1: &str, extranonce2_size: &str) -> String {
    format!(
        r#"{{"id":null,"method":"mining.set_extranonce","params":["{}",{}]}}"#,
        extranonce1, extranonce2_size
    )
}

/// The `mining.notify` the fake pool sends.
pub fn notify() -> String {
    notify_with(
        &MERKLE_BRANCH.map(String::from),
        &format!("{:08x}", HEADER_VERSION),
        &format!("{:08x}", HEADER_BITS),
        &format!("{:08x}", HEADER_TIME),
    )
}

/// A `mining.notify` whose merkle branch and header fields are whatever a test
/// wants them to be: a pool is free to send anything here.
pub fn notify_with(merkle_branch: &[String], version: &str, bits: &str, time: &str) -> String {
    let branch: Vec<String> = merkle_branch
        .iter()
        .map(|node| format!(r#""{}""#, node))
        .collect();
    format!(
        r#"{{"id":null,"method":"mining.notify","params":["{}","{}","{}","{}",[{}],"{}","{}","{}",true]}}"#,
        JOB_ID,
        PREV_HASH,
        COINBASE_1,
        COINBASE_2,
        branch.join(","),
        version,
        bits,
        time,
    )
}

/// An address on the loopback interface that nothing listens on: a port is
/// taken and given up again right away.
pub async fn closed_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("we should be able to take a loopback port");
    listener
        .local_addr()
        .expect("the listener should have an address")
        .to_string()
}
