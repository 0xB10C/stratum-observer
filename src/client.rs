use crate::types::{JobUpdate, Pool};
use crate::utils;
use async_channel::{bounded, Receiver, Sender};
use async_std::net::{Shutdown, ToSocketAddrs};
use async_std::{
    io::BufReader,
    net::TcpStream,
    prelude::*,
    sync::{Arc, Mutex},
    task,
};
use chrono::prelude::*;
use chrono::TimeDelta;
use log::warn;
use log::{debug, error, info};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};
use sv1_api::{
    client_to_server,
    error::Error,
    json_rpc, server_to_client,
    utils::{Extranonce, HexU32Be},
    ClientStatus, IsClient,
};

const USER_AGENT: &str = "stratum-observer";
/// The longest line we take from a pool, in bytes, not counting the `\n` or
/// `\r\n` that ends it. The longest line a pool sends is a job: two parts of
/// a coinbase transaction and a merkle branch, in hex. That is a kilobyte or
/// two for most pools, but a pool that pays many miners right from the
/// coinbase sends coinbase parts of tens of kilobytes, and a longer line costs
/// us the connection - the next one would fail the same way, and we would
/// lose the pool for good. So the limit sits far above any real job. It still
/// bounds what a pool can make us hold: ten lines queued for handling, one on
/// its way into the queue and one being handled, so about a dozen times the
/// limit per connection. Bytes that are not UTF-8 each become a replacement
/// character of three bytes, so a line of them can take up to three times as
/// much.
const MAX_LINE_LENGTH_BYTES: usize = 1024 * 1024;
/// How much we read from a connection at a time, in bytes. A long line takes
/// several reads, and one read can hold several lines.
const READ_CHUNK_BYTES: usize = 8192;
/// The default no-job timeout in seconds.
const STRATUM_JOB_TIMEOUT_SECONDS: u64 = 60;
/// How long we wait for a pool to answer our subscribe. A pool that has taken
/// the connection has nothing to work out before answering, so this is about
/// giving up on a pool that never will.
const SUBSCRIBE_RESPONSE_TIMEOUT_SECONDS: u64 = 10;
/// How long to wait before handing a pool that did not answer our subscribe
/// back to the caller. Such a pool is overloaded or does not speak stratum,
/// and asking again right away would make for a new connection and a warning
/// in the log every ten seconds. With the time we waited for the answer, this
/// has us try such a pool about once a minute.
const UNANSWERED_SUBSCRIBE_RETRY_DELAY_SECONDS: u64 = 50;
/// The default max lifetime of a connection to a stratum server.
const STRATUM_CONNECTION_MAX_LIFETIME_SECONDS: u32 = 590; // just below 10 minutes as some pools disconnect after 10 minutes
/// The largest extranonce2 we take from a pool, in bytes. Pools ask for four
/// or eight bytes, and both the extranonce1 and the extranonce2 have to fit
/// into the input script of the coinbase next to the block height and the tag
/// of the pool, so 32 bytes is already far more than any pool asks for. The
/// library we read stratum with does not take an extranonce1 of more than 32
/// bytes either: it panics on one while reading the message. The database and
/// websocket tasks build the coinbase of every job (in src/types.rs) with an
/// extranonce2 of the size a pool claims to want, so every job costs them at
/// least that many bytes.
const MAX_EXTRANONCE2_SIZE: usize = 32;
/// How long to wait before handing a pool whose address we could not work out
/// back to the caller, so it doesn't retry in a tight loop.
const ENDPOINT_RETRY_DELAY_SECONDS: u64 = 3;
/// How much of a line from a pool we put into a log message. A pool can send
/// us a very long line, which we don't want to repeat in full.
const LOGGED_LINE_LIMIT: usize = 256;
/// How long to wait before handing a pool back to the caller after one of its
/// messages crashed the stratum library. A pool whose handshake holds such a
/// message sends it on every connection, which would otherwise make for a new
/// connection and an error in the log every couple of seconds. A pool hands
/// out a job right after the handshake, so a message that crashes the library
/// only once costs us about this long without jobs.
const CRASHING_MESSAGE_RETRY_DELAY_SECONDS: u64 = 30;

/// How long to wait before handing a pool that refused to authorize us back
/// to the caller. A refusal is almost always a user name or password the pool
/// does not know, which only a change to the configuration fixes, and a pool
/// may ban an address that keeps knocking. A minute makes that about 1,400
/// attempts a day instead of one every two seconds, and still picks a pool up
/// again soon after a refusal that was only a hiccup on its side.
const REFUSED_AUTHORIZATION_RETRY_DELAY_SECONDS: u64 = 60;

/// Why the client gives up on a connection to a pool.
#[derive(Debug, PartialEq, Eq)]
enum DisconnectReason {
    /// The connection has been open for longer than the pool allows.
    MaxLifetime,
    /// The pool has not sent a job in a long time.
    JobTimeout,
}

/// Decides whether a connection should be closed, from how long it has been
/// open and how long ago the pool sent its last job. A connection on which no
/// job has arrived yet is left alone: the handshake may still be going on.
fn should_disconnect(
    duration_connected: TimeDelta,
    max_lifetime_seconds: u32,
    time_since_last_notify: Option<Duration>,
    job_timeout: Duration,
) -> Option<DisconnectReason> {
    if duration_connected > TimeDelta::seconds(max_lifetime_seconds.into()) {
        return Some(DisconnectReason::MaxLifetime);
    }
    match time_since_last_notify {
        Some(elapsed) if elapsed > job_timeout => Some(DisconnectReason::JobTimeout),
        _ => None,
    }
}

/// A line from a pool as it goes into a log message: a pool can send us lines
/// that are far too long to log in full.
fn shortened(line: &str) -> String {
    match line.char_indices().nth(LOGGED_LINE_LIMIT) {
        Some((end, _)) => format!("{}... ({} bytes in total)", &line[..end], line.len()),
        None => line.to_string(),
    }
}

fn extranonce_from_hex<'a>(hex: &str) -> Extranonce<'a> {
    let data = utils::decode_hex(hex).unwrap();
    Extranonce::try_from(data).expect("Failed to convert hex to U256")
}

/// A pool sent a line longer than we take.
#[derive(Debug, PartialEq, Eq)]
struct LineTooLong;

/// Puts the lines a pool sends back together from what we read off the
/// connection. It takes the bytes one at a time, so a pool can not make us
/// hold on to a line that has no end.
struct LineBuffer {
    line: Vec<u8>,
    max_line_bytes: usize,
}

impl LineBuffer {
    fn new(max_line_bytes: usize) -> LineBuffer {
        LineBuffer {
            line: Vec::new(),
            max_line_bytes,
        }
    }

    /// Takes the next byte from the pool. Hands back the line once the byte
    /// ends it, without the `\n` or `\r\n` it ended with, and an error as soon
    /// as the line is longer than we take, not counting its end. A line that
    /// is not UTF-8 is handed on with replacement characters in it, for the
    /// stratum parser to make of it what it can.
    fn push(&mut self, byte: u8) -> Result<Option<String>, LineTooLong> {
        if byte == b'\n' {
            return Ok(Some(self.take_line()));
        }
        self.line.push(byte);
        // A `\r` may yet turn out to be part of the end of the line.
        let length = self.line.len() - usize::from(byte == b'\r');
        if length > self.max_line_bytes {
            return Err(LineTooLong);
        }
        Ok(None)
    }

    /// The last line, once the pool has closed the connection: a pool can
    /// hang up without ending it.
    fn finish(&mut self) -> Option<String> {
        let line = self.take_line();
        (!line.is_empty()).then_some(line)
    }

    fn take_line(&mut self) -> String {
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        let line = String::from_utf8_lossy(&self.line).into_owned();
        self.line.clear();
        line
    }
}

pub struct Client<'a> {
    pool: Pool,
    job_sender: Sender<JobUpdate<'a>>,
    message_id: u64,
    /// Whether the pool has answered our subscribe and the library has taken
    /// over the extranonce of the answer. Unlike the status, which the library
    /// sets back on every answer to a configure, nothing clears it.
    subscribe_answered: bool,
    time_connected: DateTime<Utc>,
    time_last_notify: Option<Instant>,
    extranonce1: Extranonce<'a>,
    extranonce2_size: usize,
    version_rolling_mask: Option<HexU32Be>,
    version_rolling_min_bit: Option<HexU32Be>,
    status: ClientStatus,
    /// Whether the pool has handed out the extranonce we build the coinbases
    /// of its jobs with. Until it has, the client only holds placeholders.
    subscribed: bool,
    last_notify: Option<server_to_client::Notify<'a>>,
    sent_authorize_request: Vec<(u64, String)>, // (id, user_name)
    authorized: Vec<String>,
    receiver_incoming: Receiver<String>,
    sender_outgoing: Sender<String>,
    sender_shutdown: Sender<bool>,
    shutting_down: bool,
    /// How long [Client::run] waits before it returns once the connection is
    /// over. Set when the client gives up for a reason that connecting again
    /// right away would only run into again.
    retry_delay: Option<Duration>,
}

impl Client<'static> {
    /// Builds a client that talks to a pool through the given channels. [Self::run]
    /// wires the channels up to a TCP connection; tests can hand the client
    /// channels of their own and feed stratum messages in without a socket.
    pub fn new(
        pool: Pool,
        job_sender: Sender<JobUpdate<'static>>,
        receiver_incoming: Receiver<String>,
        sender_outgoing: Sender<String>,
        sender_shutdown: Sender<bool>,
    ) -> Client<'static> {
        Client {
            pool,
            message_id: 0,
            subscribe_answered: false,
            job_sender,
            time_last_notify: None,
            time_connected: Utc::now(),
            extranonce1: extranonce_from_hex("00000000"),
            extranonce2_size: 2,
            version_rolling_mask: None,
            version_rolling_min_bit: None,
            status: ClientStatus::Init,
            subscribed: false,
            last_notify: None,
            sent_authorize_request: vec![],
            authorized: vec![],
            receiver_incoming,
            sender_outgoing,
            sender_shutdown,
            shutting_down: false,
            retry_delay: None,
        }
    }

    pub async fn run(pool: &Pool, job_sender: Sender<JobUpdate<'static>>) {
        // We can't do anything without an address to connect to. Return, so
        // the caller can call us again - the endpoint may be a name that only
        // resolves later, or the configuration may be fixed in the meantime.
        let socket = match pool.endpoint.to_socket_addrs().await {
            Ok(mut addresses) => match addresses.next() {
                Some(socket) => socket,
                None => {
                    error!(
                        "No address found for pool '{}' ({}).",
                        pool.name, pool.endpoint
                    );
                    task::sleep(Duration::from_secs(ENDPOINT_RETRY_DELAY_SECONDS)).await;
                    return;
                }
            },
            Err(e) => {
                error!(
                    "Could not look up the address of pool '{}' ({}): {}",
                    pool.name, pool.endpoint, e
                );
                task::sleep(Duration::from_secs(ENDPOINT_RETRY_DELAY_SECONDS)).await;
                return;
            }
        };

        let stream = loop {
            match TcpStream::connect(socket).await {
                Ok(st) => {
                    info!("Connected to pool '{}'", pool.name);
                    break st;
                }
                Err(_) => {
                    warn!("Pool '{}' unreachable...", pool.name);
                    task::sleep(Duration::from_secs(2)).await;
                    // TODO: backoff
                    continue;
                }
            }
        };

        let arc_stream = Arc::new(stream);

        let (reader, writer) = (arc_stream.clone(), arc_stream.clone());
        let (sender_incoming, receiver_incoming) = bounded(10);
        let (sender_outgoing, receiver_outgoing) = bounded(10);
        let (sender_shutdown, receiver_shutdown) = bounded(1);

        let client = Client::new(
            pool.clone(),
            job_sender,
            receiver_incoming,
            sender_outgoing,
            sender_shutdown,
        );

        let client = Arc::new(Mutex::new(client));

        // Inbound message receive task
        let cloned = client.clone();
        let inbound_pool_name = pool.name.clone();
        task::spawn(async move {
            let mut reader = BufReader::new(&*reader);
            let mut chunk = vec![0u8; READ_CHUNK_BYTES];
            let mut lines = LineBuffer::new(MAX_LINE_LENGTH_BYTES);
            'read: loop {
                let read = match reader.read(&mut chunk).await {
                    // The pool closed the connection. Hand on what it sent
                    // last, even if it never ended the line.
                    Ok(0) => {
                        if let Some(message) = lines.finish() {
                            let _ = sender_incoming.send(message).await;
                        }
                        break;
                    }
                    Ok(read) => read,
                    Err(e) => {
                        warn!("could not read incoming message: {}", e);
                        break;
                    }
                };
                for byte in &chunk[..read] {
                    match lines.push(*byte) {
                        Ok(None) => {}
                        Ok(Some(message)) => {
                            if let Err(e) = sender_incoming.send(message).await {
                                debug!(
                                    "Could not send received message into processing channel: {}",
                                    e
                                );
                                break 'read;
                            }
                        }
                        Err(LineTooLong) => {
                            warn!(
                                "'{}' sent a line of more than {} bytes: giving up on the connection",
                                inbound_pool_name, MAX_LINE_LENGTH_BYTES
                            );
                            break 'read;
                        }
                    }
                }
            }
            Client::shut_down_shared(&cloned).await;
        });

        // Outbound message send task
        let outbound_pool_clone = pool.clone();
        task::spawn(async move {
            loop {
                match receiver_outgoing.recv().await {
                    Ok(message) => {
                        if let Err(e) = (&*writer).write_all(message.as_bytes()).await {
                            debug!("Failed to send stratum message to '{}'. Stopping outbound message send task: {}", outbound_pool_clone.name, e);
                            break;
                        };
                    }
                    Err(e) => {
                        debug!("Outbound message receiver to '{}' is closed. Stopping outbound message send task: {}", outbound_pool_clone.name, e);
                        break;
                    }
                }
            }
            debug!(
                "Closed outbound send task to '{}'.",
                outbound_pool_clone.name
            );
        });

        // Message parsing and processing task
        let cloned = client.clone();
        task::spawn(async move {
            loop {
                if let Some(mut self_) = cloned.try_lock() {
                    // The client has already been stopped elsewhere, for
                    // example because the pool closed the connection. Hand on
                    // the messages that did arrive before stopping.
                    if self_.shutting_down && self_.receiver_incoming.is_empty() {
                        break;
                    }
                    let incoming = self_.receiver_incoming.try_recv();
                    self_.parse_message(incoming).await;

                    // close the connection when it has been open for too long
                    // or when the pool stopped sending jobs
                    let duration_connected = Utc::now() - self_.time_connected;
                    let max_lifetime: u32 = self_
                        .pool
                        .max_lifetime
                        .unwrap_or(STRATUM_CONNECTION_MAX_LIFETIME_SECONDS);
                    let job_timeout = Duration::from_secs(STRATUM_JOB_TIMEOUT_SECONDS);
                    if let Some(reason) = should_disconnect(
                        duration_connected,
                        max_lifetime,
                        self_.time_last_notify.map(|time| time.elapsed()),
                        job_timeout,
                    ) {
                        match reason {
                            DisconnectReason::MaxLifetime => debug!(
                                "Closing connection to {} as the connection is {:?} old (max_lifetime={}s)",
                                self_.pool.name, duration_connected, max_lifetime,
                            ),
                            DisconnectReason::JobTimeout => warn!(
                                "No notify from {} in more than {}s: disconnecting...",
                                self_.pool.name, STRATUM_JOB_TIMEOUT_SECONDS
                            ),
                        }
                        self_.shutdown();
                        break;
                    }
                }
                // It's healthy to sleep after giving up the lock so the other thread has a shot
                // at acquiring it - it also prevents pegging the cpu
                task::sleep(Duration::from_millis(100)).await;
            }
        });

        // Set the connection up: say what we support, ask for the extranonce
        // once, and authorize once the pool has handed it out. Asking again
        // would only pile up subscriptions at a pool that is slow to answer.
        {
            let mut client_ = client.lock().await;
            client_.send_configure().await;
            client_.send_subscribe().await;
        }
        let subscribe_deadline =
            Instant::now() + Duration::from_secs(SUBSCRIBE_RESPONSE_TIMEOUT_SECONDS);
        loop {
            let mut client_ = client.lock().await;
            // We go by a flag of our own rather than by the status the library
            // keeps: an answer to the configure sets the status back, so one
            // that comes in after the answer to the subscribe would hide it.
            if client_.subscribe_answered {
                client_.send_authorize().await;
                break;
            }
            // The connection is already going away, so go straight to
            // waiting for the shutdown below.
            if client_.shutting_down {
                break;
            }
            if Instant::now() >= subscribe_deadline {
                warn!(
                    "Pool '{}' did not answer our subscribe within {}s: giving up on the connection and waiting {}s before trying again",
                    pool.name, SUBSCRIBE_RESPONSE_TIMEOUT_SECONDS, UNANSWERED_SUBSCRIBE_RETRY_DELAY_SECONDS
                );
                client_.retry_delay = Some(Duration::from_secs(
                    UNANSWERED_SUBSCRIBE_RETRY_DELAY_SECONDS,
                ));
                client_.shutdown();
                break;
            }
            drop(client_);
            task::sleep(Duration::from_millis(100)).await;
        }

        // Wait for the client to be shut down, then close the connection. If
        // the channel closes without a shutdown having been sent, we report
        // that and return all the same.
        match receiver_shutdown.recv().await {
            Ok(_) => {
                // Try to shut down the stream. On errors, do nothing - just terminate this client (and open a new one).
                let _ = arc_stream.shutdown(Shutdown::Both);
                // The caller connects again as soon as we return, so
                // wait here if the client asked for it - with the
                // connection already closed.
                let retry_delay = client.lock().await.retry_delay;
                if let Some(delay) = retry_delay {
                    task::sleep(delay).await;
                }
            }
            Err(e) => {
                error!("Shutdown receiver closed before receiving shutdown: {}", e);
            }
        }
    }

    /// Shuts down a client that the tasks of a connection share. Waits for the
    /// client to be free: skipping the shutdown because another task happens to
    /// hold it would leave us sitting on a connection that is already gone.
    /// Waiting is safe, as the other tasks only hold the client briefly.
    async fn shut_down_shared(client: &Arc<Mutex<Client<'static>>>) {
        let mut client = client.lock().await;
        debug!("Stopping the client for '{}'", client.pool.name);
        client.shutdown();
    }

    /// Whether the message is a pool saying no to the authorize we sent. A
    /// pool that will not have us sends us no jobs, so there is nothing to
    /// wait for on the connection - and sitting on it until it reaches its age
    /// makes the next attempt look like the first one.
    fn is_refused_authorization(&self, msg: &json_rpc::Message) -> bool {
        // A pool can say no either with a result of false or with an error.
        // A response read from a line is always an OkResponse, even one that
        // carries an error: the library tries the kinds of message in turn,
        // and OkResponse comes first and holds the same fields. Only a
        // response built in code can be an ErrorResponse, which we read just
        // the same.
        let response = match msg {
            json_rpc::Message::OkResponse(response) => response,
            json_rpc::Message::ErrorResponse(response) => response,
            _ => return false,
        };
        let answers_our_authorize = self
            .sent_authorize_request
            .iter()
            .any(|(id, _)| *id == response.id);
        answers_our_authorize
            && (response.error.is_some() || response.result != serde_json::Value::Bool(true))
    }

    async fn parse_message(
        &mut self,
        incoming_message: Result<String, async_channel::TryRecvError>,
    ) {
        if let Ok(line) = incoming_message {
            debug!("recv from {}: {}", self.pool.name, line);
            match serde_json::from_str(&line) {
                Ok(msg) => {
                    let refused_us = self.is_refused_authorization(&msg);
                    self.handle_parsed_message(msg, &line);
                    if refused_us {
                        error!(
                            "'{}' refused to authorize '{}': giving up on the connection and waiting {}s before trying again",
                            self.pool.name, self.pool.user, REFUSED_AUTHORIZATION_RETRY_DELAY_SECONDS
                        );
                        self.retry_delay = Some(Duration::from_secs(
                            REFUSED_AUTHORIZATION_RETRY_DELAY_SECONDS,
                        ));
                        self.shutdown();
                    }
                }
                Err(e) => {
                    warn!("could not parse message: {} - msg={}", e, shortened(&line));
                }
            }
        }
    }

    /// Hands a message to the stratum library.
    ///
    /// The library panics on a number of messages a pool is free to send us:
    /// a merkle branch entry of the wrong length, a subscribe answer shaped
    /// differently than it assumes, an extranonce1 of more than 32 bytes, a
    /// hex field longer than it expects. The panics happen while the message
    /// is being read, so they cannot be headed off by checking single fields,
    /// and they would take down the task that handles the messages - the one
    /// task that hands on the jobs and closes a connection that goes quiet or
    /// grows too old. So we catch them here, which works because panics
    /// unwind (nothing sets `panic = "abort"`), and give up on the connection
    /// instead. No further line is handled with this client, so whatever the
    /// library left behind half-done goes away with it, and the caller opens
    /// a new connection once [Client::run] has waited a while.
    ///
    /// The overlong hex field only panics because arithmetic overflow is
    /// checked, in release builds too (see Cargo.toml). Without the checks the
    /// subtraction that works out its length wraps, and the library loops
    /// until the process runs out of memory, which nothing here can catch.
    fn handle_parsed_message(&mut self, msg: json_rpc::Message, line: &str) {
        match catch_unwind(AssertUnwindSafe(|| self.handle_message(msg))) {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => warn!(
                "could not handle '{}' message (ignoring): {}",
                self.pool.name,
                shortened(&e.to_string())
            ),
            Err(_) => {
                error!(
                    "A message from '{}' crashed the stratum message parser: giving up on the connection and waiting {}s before trying again. message={}",
                    self.pool.name,
                    CRASHING_MESSAGE_RETRY_DELAY_SECONDS,
                    shortened(line),
                );
                self.retry_delay = Some(Duration::from_secs(CRASHING_MESSAGE_RETRY_DELAY_SECONDS));
                self.shutdown();
                // The lines that were queued behind this one go unhandled.
                while self.receiver_incoming.try_recv().is_ok() {}
            }
        }
    }

    async fn send_message(&mut self, msg: &json_rpc::Message) {
        let content =
            serde_json::to_string(&msg).expect("could not serialize message as JSON string");
        debug!("sending to {}: {}", self.pool.name, content);
        if let Err(e) = self.sender_outgoing.send(format!("{}\n", content)).await {
            warn!("could not send message to '{}': {}", self.pool.name, e);
            self.shutdown();
        } else {
            self.message_id += 1;
        }
    }

    pub async fn send_subscribe(&mut self) {
        // Subscribing before the configure is an error, which we report rather
        // than wait out: nothing here can change the status of the client.
        let subscribe = self.subscribe(self.message_id, None);
        match subscribe {
            Ok(subscribe) => self.send_message(&subscribe).await,
            Err(e) => warn!(
                "could not build the subscribe message for '{}': {}",
                self.pool.name, e
            ),
        }
    }

    pub async fn send_authorize(&mut self) {
        if let Ok(authorize) = self.authorize(
            self.message_id,
            self.pool.user.clone(),
            self.pool.password.clone().unwrap_or_default(),
        ) {
            self.send_message(&authorize).await;
        }
    }

    pub async fn send_configure(&mut self) {
        let configure = self.configure(self.message_id);
        self.send_message(&configure).await;
        // since we currently don't need to configure anything, treat
        // having send the configure message as being configured.
        // This allows us to support pools that don't respond to the (optional)
        // configure message.
        self.status = ClientStatus::Configured;
    }
}

impl<'a> Client<'a> {
    /// Whether the size a pool wants the extranonce2 to have is one we can
    /// work with. There is nothing to carry on with from a size we do not
    /// believe: keeping the one we have would make us report coinbases that
    /// differ from the ones being mined, and taking the new one over would
    /// make us allocate it for every job. So we give up on the connection and
    /// let the caller open a new one.
    fn extranonce2_size_is_plausible(&mut self, size: usize, message: &str) -> bool {
        if size <= MAX_EXTRANONCE2_SIZE {
            return true;
        }
        warn!(
            "'{}' asked for an extranonce2 of {} bytes in {}, more than the {} bytes we take from a pool: giving up on the connection",
            self.pool.name, size, message, MAX_EXTRANONCE2_SIZE
        );
        // We do not know what the pool builds its coinbases with any more, so
        // no job of this connection can be reported, not even one that is
        // still waiting to be handled: none of the lines queued behind this
        // one is.
        self.subscribed = false;
        self.shutdown();
        while self.receiver_incoming.try_recv().is_ok() {}
        false
    }

    /// Stops the client: the tasks around the connection wind down and
    /// [Client::run] returns, so the caller can open a new connection. Takes
    /// no await, so the message handlers can call it too.
    pub fn shutdown(&mut self) {
        if !self.shutting_down {
            self.sender_outgoing.close();
            self.receiver_incoming.close();
            // The channel takes one shutdown and we only ever send one, so an
            // error here means nobody is waiting for it any more.
            if let Err(e) = self.sender_shutdown.try_send(true) {
                debug!(
                    "Nobody to tell that the client for '{}' is stopping: {}",
                    self.pool.name, e
                );
            }
            self.shutting_down = true;
        }
    }
}

impl<'a> IsClient<'a> for Client<'a> {
    fn handle_set_difficulty(
        &mut self,
        _conf: &mut server_to_client::SetDifficulty,
    ) -> Result<(), Error<'a>> {
        Ok(())
    }

    fn handle_set_extranonce(
        &mut self,
        conf: &mut server_to_client::SetExtranonce,
    ) -> Result<(), Error<'a>> {
        // Refusing the new extranonce takes nothing more than not applying it:
        // the client has given up on the connection by then.
        if !self.extranonce2_size_is_plausible(conf.extra_nonce2_size, "mining.set_extranonce") {
            return Ok(());
        }
        // These replace what the pool handed out when we subscribed. Every
        // coinbase from the next job on is built with them, so we have to take
        // them over - sticking to the old ones would make the coinbases we
        // report differ from the ones that are being mined.
        let extranonce1: Vec<u8> = conf.extra_nonce1.clone().into();
        debug!(
            "{} handed out a new extranonce1={} with extranonce2_size={}",
            self.pool.name,
            utils::encode_hex(&extranonce1),
            conf.extra_nonce2_size,
        );
        self.set_extranonce1(Extranonce::try_from(extranonce1)?);
        self.set_extranonce2_size(conf.extra_nonce2_size);
        Ok(())
    }

    fn handle_set_version_mask(
        &mut self,
        _conf: &mut server_to_client::SetVersionMask,
    ) -> Result<(), Error<'a>> {
        Ok(())
    }

    fn handle_notify(&mut self, notify: server_to_client::Notify<'a>) -> Result<(), Error<'a>> {
        // The coinbase of a job can only be put back together with the
        // extranonce the pool hands out when we subscribe. Before that answer
        // the client holds placeholders, and a pool that happens to use an
        // extranonce of the same shape would leave us with rows that look
        // perfectly healthy while naming an extranonce nobody mined with. So
        // we drop the job, and we do not let it count as a job either: a pool
        // must not be able to hold a connection open with jobs we throw away.
        if !self.subscribed {
            warn!(
                "'{}' sent a job before handing out an extranonce: dropping the job",
                self.pool.name
            );
            return Ok(());
        }
        self.time_last_notify = Some(Instant::now());
        self.last_notify = Some(notify.clone());
        let job_update = JobUpdate {
            timestamp: Utc::now(),
            pool: self.pool.clone(),
            job: notify.clone(),
            extranonce1: self.extranonce1.clone(),
            extranonce2_size: self.extranonce2_size,
            time_connected: self.time_connected,
        };
        match self.job_sender.try_send(job_update) {
            Ok(()) => {}
            // Nobody is reading the jobs any more, so there is no point in
            // staying connected to the pool and reporting this for every job
            // that comes in.
            Err(async_channel::TrySendError::Closed(_)) => {
                error!(
                    "Nobody is reading the jobs of {} any more: stopping the client",
                    self.pool.name
                );
                self.shutdown();
            }
            Err(e) => error!("Failed to send JobUpdate for {}: {}", self.pool.name, e),
        }
        Ok(())
    }

    fn handle_configure(
        &mut self,
        _conf: &mut server_to_client::Configure,
    ) -> Result<(), Error<'a>> {
        Ok(())
    }

    fn handle_subscribe(
        &mut self,
        subscribe: &server_to_client::Subscribe<'a>,
    ) -> Result<(), Error<'a>> {
        // Only an error keeps the library from applying the answer, and with
        // it a size we do not believe. The error is logged as a message we
        // could not handle, right after the warning that says why.
        if !self.extranonce2_size_is_plausible(
            subscribe.extra_nonce2_size,
            "the answer to our subscribe",
        ) {
            return Err(Error::IncorrectClientStatus(
                "mining.subscribe with an extranonce2 size we do not take".to_string(),
            ));
        }
        // The library applies the extranonce of the answer as soon as we
        // return, so from here on the client can report jobs.
        self.subscribed = true;
        Ok(())
    }

    fn set_extranonce1(&mut self, extranonce1: Extranonce<'a>) {
        self.extranonce1 = extranonce1;
    }

    fn extranonce1(&self) -> Extranonce<'a> {
        self.extranonce1.clone()
    }

    fn set_extranonce2_size(&mut self, extra_nonce2_size: usize) {
        self.extranonce2_size = extra_nonce2_size;
    }

    fn extranonce2_size(&self) -> usize {
        self.extranonce2_size
    }

    fn version_rolling_mask(&self) -> Option<HexU32Be> {
        self.version_rolling_mask.clone()
    }

    fn set_version_rolling_mask(&mut self, mask: Option<HexU32Be>) {
        self.version_rolling_mask = mask;
    }

    fn set_version_rolling_min_bit(&mut self, min: Option<HexU32Be>) {
        self.version_rolling_min_bit = min;
    }

    fn set_status(&mut self, status: ClientStatus) {
        // The library sets this status once it has handled an answer to the
        // subscribe, and only then.
        if status == ClientStatus::Subscribed {
            self.subscribe_answered = true;
        }
        self.status = status;
    }

    fn signature(&self) -> String {
        format!("{}", USER_AGENT)
    }

    fn status(&self) -> ClientStatus {
        self.status
    }

    fn version_rolling_min_bit(&mut self) -> Option<HexU32Be> {
        self.version_rolling_min_bit.clone()
    }

    fn id_is_authorize(&mut self, id: &u64) -> Option<String> {
        let req: Vec<&(u64, String)> = self
            .sent_authorize_request
            .iter()
            .filter(|x| x.0 == *id)
            .collect();
        match req.len() {
            0 => None,
            _ => Some(req[0].1.clone()),
        }
    }

    fn id_is_submit(&mut self, _: &u64) -> bool {
        false
    }

    fn authorize_user_name(&mut self, name: String) {
        // A pool can answer our authorize as often as it likes, and every
        // answer names the user we asked for, so only remember a new name.
        if !self.authorized.contains(&name) {
            self.authorized.push(name)
        }
    }

    fn is_authorized(&self, name: &String) -> bool {
        self.authorized.contains(name)
    }

    fn authorize(
        &mut self,
        id: u64,
        name: String,
        password: String,
    ) -> Result<json_rpc::Message, Error<'_>> {
        match self.status() {
            ClientStatus::Init => Err(Error::IncorrectClientStatus("mining.authorize".to_string())),
            _ => {
                self.sent_authorize_request.push((id, name.to_string()));
                Ok(client_to_server::Authorize { id, name, password }.into())
            }
        }
    }

    fn last_notify(&self) -> Option<server_to_client::Notify<'_>> {
        self.last_notify.clone()
    }

    fn handle_error_message(
        &mut self,
        message: sv1_api::Message,
    ) -> Result<Option<json_rpc::Message>, Error<'a>> {
        error!("{}", shortened(&format!("{:?}", message)));
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::test_support::test_pool;
    use crate::utils::encode_hex;
    use async_channel::unbounded;

    /// A `mining.notify` as a pool sends it. The coinbase parts are made up,
    /// the other fields are shaped the way a real pool shapes them.
    const NOTIFY: &str = concat!(
        r#"{"id":null,"method":"mining.notify","params":["job1","#,
        r#""9fd65203a7a1642aa5516c3cf2cd81fc6204ab560002c64b0000000000000000","#,
        r#""0100000001000000","00ffffffff00000000","#,
        r#"["00112233445566778899aabbccddeeff0f1e2d3c4b5a69788796a5b4c3d2e1f0"],"#,
        r#""20000000","17031abe","66bca309",true]}"#
    );
    /// The answer a pool gives to `mining.subscribe`: the subscriptions, the
    /// extranonce1 it hands out and the size it expects the extranonce2 to have.
    const SUBSCRIBE_RESPONSE: &str =
        r#"{"id":1,"error":null,"result":[[["mining.notify","abc"]],"f11f9113",4]}"#;
    /// A pool that has nothing to configure answers with an empty result.
    const CONFIGURE_RESPONSE: &str = r#"{"id":0,"error":null,"result":{}}"#;
    /// A pool that lets miners roll the version answers the configure with the
    /// mask of the bits it allows and the number of bits it wants rolled.
    const CONFIGURE_RESPONSE_VERSION_ROLLING: &str = concat!(
        r#"{"id":0,"error":null,"result":{"version-rolling":true,"#,
        r#""version-rolling.mask":"1fffe000","#,
        r#""version-rolling.min-bit-count":"00000005"}}"#
    );
    /// A pool handing out a new extranonce in the middle of a session.
    const SET_EXTRANONCE: &str =
        r#"{"id":null,"method":"mining.set_extranonce","params":["aabbccddee",2]}"#;

    /// A client plus the ends of its channels a test holds on to. Dropping an
    /// end would close the channel, so they all have to stay alive.
    struct Harness {
        client: Client<'static>,
        job_receiver: Receiver<JobUpdate<'static>>,
        #[allow(dead_code)]
        sender_incoming: Sender<String>,
        receiver_outgoing: Receiver<String>,
        receiver_shutdown: Receiver<bool>,
    }

    fn harness() -> Harness {
        let (job_sender, job_receiver) = unbounded();
        let (sender_incoming, receiver_incoming) = unbounded();
        let (sender_outgoing, receiver_outgoing) = unbounded();
        let (sender_shutdown, receiver_shutdown) = bounded(1);
        Harness {
            client: Client::new(
                test_pool(),
                job_sender,
                receiver_incoming,
                sender_outgoing,
                sender_shutdown,
            ),
            job_receiver,
            sender_incoming,
            receiver_outgoing,
            receiver_shutdown,
        }
    }

    /// Parses a line the way the client does before handing it to the handlers.
    fn message(line: &str) -> json_rpc::Message {
        serde_json::from_str(line).expect("the test message should be valid JSON")
    }

    /// A message as JSON, the way it goes over the wire to the pool.
    fn request_json(message: &json_rpc::Message) -> serde_json::Value {
        serde_json::to_value(message).expect("a message should serialize")
    }

    /// Reads the id and the method of everything the client has sent so far.
    fn sent_requests(receiver: &Receiver<String>) -> Vec<(u64, String)> {
        let mut requests = vec![];
        while let Ok(line) = receiver.try_recv() {
            let message: json_rpc::Message =
                serde_json::from_str(&line).expect("the client should send valid JSON");
            match message {
                json_rpc::Message::StandardRequest(request) => {
                    requests.push((request.id, request.method))
                }
                other => panic!("the client should only send requests, sent {:?}", other),
            }
        }
        requests
    }

    /// Feeds the reads to a line buffer that takes lines of up to `max` bytes,
    /// the way the client reads a connection that ends after the last read.
    /// Hands back the lines that came out, and whether one was too long.
    fn lines_of(max: usize, reads: &[&[u8]]) -> (Vec<String>, bool) {
        let mut buffer = LineBuffer::new(max);
        let mut lines = vec![];
        for read in reads {
            for byte in *read {
                match buffer.push(*byte) {
                    Ok(Some(line)) => lines.push(line),
                    Ok(None) => {}
                    Err(LineTooLong) => return (lines, true),
                }
            }
        }
        lines.extend(buffer.finish());
        (lines, false)
    }

    /// The limit is on what a line says, not on how it ends: a line as long
    /// as we take is taken whether it ends in `\n` or `\r\n`, and one byte
    /// more is too long either way.
    #[test]
    fn a_line_at_the_limit_is_taken_and_one_byte_more_is_not() {
        let max = 8;
        assert_eq!(
            lines_of(max, &[b"12345678\n"]),
            (vec!["12345678".to_string()], false)
        );
        assert_eq!(
            lines_of(max, &[b"12345678\r\n"]),
            (vec!["12345678".to_string()], false)
        );
        assert_eq!(lines_of(max, &[b"123456789\n"]), (vec![], true));
        assert_eq!(lines_of(max, &[b"123456789\r\n"]), (vec![], true));
        // A `\r` inside a line is part of what it says.
        assert_eq!(lines_of(max, &[b"1234567\r8\n"]), (vec![], true));
        // A line that never ends is refused as soon as it is too long, not
        // when it ends.
        assert_eq!(lines_of(max, &[b"123456789"]), (vec![], true));
        assert_eq!(
            lines_of(max, &[b"ok\n", b"123456789"]),
            (vec!["ok".to_string()], true)
        );

        // And the limit the client runs with.
        let at_the_limit = "x".repeat(MAX_LINE_LENGTH_BYTES);
        let (lines, too_long) =
            lines_of(MAX_LINE_LENGTH_BYTES, &[at_the_limit.as_bytes(), b"\r\n"]);
        assert!(!too_long);
        assert_eq!(lines, vec![at_the_limit.clone()]);
        let (_, too_long) = lines_of(MAX_LINE_LENGTH_BYTES, &[at_the_limit.as_bytes(), b"x\n"]);
        assert!(too_long);
    }

    #[test]
    fn lines_are_put_back_together_from_the_reads() {
        // Several lines in one read, with either end, and an empty one.
        assert_eq!(
            lines_of(64, &[b"one\ntwo\r\n\nthree\n"]),
            (
                vec![
                    "one".to_string(),
                    "two".to_string(),
                    String::new(),
                    "three".to_string()
                ],
                false
            )
        );
        // One line over several reads, with the `\r\n` split between two.
        assert_eq!(
            lines_of(64, &[b"on", b"e\r", b"\ntwo\n"]),
            (vec!["one".to_string(), "two".to_string()], false)
        );
        // A character of several bytes, split between two reads.
        let snowman = "\u{2603}".as_bytes();
        assert_eq!(
            lines_of(64, &[&[b'a', snowman[0]], &[snowman[1], snowman[2], b'\n']]),
            (vec!["a\u{2603}".to_string()], false)
        );
    }

    /// A pool can hang up in the middle of a line. What it sent is handed on
    /// all the same, without a `\r` it may have ended with.
    #[test]
    fn the_last_line_is_handed_on_when_the_pool_hangs_up() {
        assert_eq!(
            lines_of(64, &[b"one\ntw", b"o"]),
            (vec!["one".to_string(), "two".to_string()], false)
        );
        assert_eq!(
            lines_of(64, &[b"one\ntwo\r"]),
            (vec!["one".to_string(), "two".to_string()], false)
        );
        // Nothing after the last end of a line is no line at all.
        assert_eq!(lines_of(64, &[b"one\n"]), (vec!["one".to_string()], false));
        assert_eq!(lines_of(64, &[b""]), (vec![], false));
    }

    /// Bytes that are not UTF-8 used to end the connection. They are handed
    /// on as replacement characters now, and the stratum parser decides what
    /// to make of the line.
    #[test]
    fn a_line_that_is_not_utf8_is_handed_on_with_replacement_characters() {
        assert_eq!(
            lines_of(64, &[b"a\xffb\n"]),
            (vec!["a\u{fffd}b".to_string()], false)
        );
    }

    #[test]
    fn a_configure_response_configures_the_client() {
        let mut h = harness();
        assert_eq!(h.client.status, ClientStatus::Init);

        let answer = h
            .client
            .handle_message(message(CONFIGURE_RESPONSE))
            .expect("a configure response should be handled");

        assert_eq!(h.client.status, ClientStatus::Configured);
        // The library answers a configure response with a subscribe message. We
        // send our own subscribe, so we ignore it - it just must not be an error.
        assert!(answer.is_some());

        // A pool that configures nothing leaves the version rolling off, so the
        // next configure asks for nothing again.
        assert_eq!(h.client.version_rolling_mask(), None);
        assert_eq!(h.client.version_rolling_min_bit(), None);
        assert_eq!(
            request_json(&h.client.configure(4)),
            serde_json::json!({
                "id": 4,
                "method": "mining.configure",
                "params": [[], {}],
            })
        );
    }

    /// What a pool answers to the configure decides how the miners on it may
    /// roll the version of the jobs we report. The client stores the settings,
    /// and a configure request built afterwards carries them.
    #[test]
    fn a_configure_response_sets_the_version_rolling() {
        let mut h = harness();
        assert_eq!(h.client.version_rolling_mask(), None);
        assert_eq!(h.client.version_rolling_min_bit(), None);

        h.client
            .handle_message(message(CONFIGURE_RESPONSE_VERSION_ROLLING))
            .expect("a configure response should be handled");

        assert_eq!(h.client.version_rolling_mask(), Some(HexU32Be(0x1fffe000)));
        assert_eq!(h.client.version_rolling_min_bit(), Some(HexU32Be(5)));
        assert_eq!(h.client.status, ClientStatus::Configured);

        // A configure request built now carries what the pool handed out.
        assert_eq!(
            request_json(&h.client.configure(9)),
            serde_json::json!({
                "id": 9,
                "method": "mining.configure",
                "params": [
                    ["version-rolling"],
                    {
                        "version-rolling.mask": "1fffe000",
                        "version-rolling.min-bit-count": "00000005",
                    },
                ],
            })
        );
    }

    #[test]
    fn a_subscribe_response_sets_the_extranonce() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;

        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");

        assert_eq!(encode_hex(h.client.extranonce1.as_ref()), "f11f9113");
        assert_eq!(h.client.extranonce2_size, 4);
        assert_eq!(h.client.status, ClientStatus::Subscribed);
        // Both are needed to build the coinbase of a job, so they are also what
        // the client reports to whoever asks it.
        assert_eq!(encode_hex(h.client.extranonce1().as_ref()), "f11f9113");
        assert_eq!(IsClient::extranonce2_size(&h.client), 4);
    }

    /// A pool may answer the subscribe before the configure. The library sets
    /// the status back to configured on the answer to the configure, but the
    /// client still has to know that it has the extranonce: it is what the
    /// client waits for before it authorizes.
    #[test]
    fn a_late_configure_response_does_not_hide_the_subscribe_answer() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        assert!(!h.client.subscribe_answered);

        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");
        assert!(h.client.subscribe_answered);
        h.client
            .handle_message(message(CONFIGURE_RESPONSE))
            .expect("a configure response should be handled");

        assert_eq!(h.client.status, ClientStatus::Configured);
        assert!(h.client.subscribe_answered);
        assert_eq!(encode_hex(h.client.extranonce1.as_ref()), "f11f9113");
    }

    /// A pool can hand out a new extranonce in the middle of a session. Every
    /// coinbase from the next job on is built with it, so the client has to
    /// take it over - keeping the old one would make the coinbases it reports
    /// differ from the ones that are being mined.
    #[test]
    fn a_new_extranonce_replaces_the_one_from_the_subscribe() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");

        h.client
            .handle_message(message(SET_EXTRANONCE))
            .expect("a set_extranonce should be handled");

        assert_eq!(encode_hex(h.client.extranonce1.as_ref()), "aabbccddee");
        assert_eq!(h.client.extranonce2_size, 2);

        // The next job is reported with the new values.
        h.client
            .handle_message(message(NOTIFY))
            .expect("a notify should be handled");
        let job = h.job_receiver.try_recv().expect("there should be a job");
        assert_eq!(encode_hex(job.extranonce1.as_ref()), "aabbccddee");
        assert_eq!(job.extranonce2_size, 2);
    }

    #[test]
    fn a_notify_becomes_a_single_job_update() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");
        assert!(h.client.time_last_notify.is_none());
        assert!(h.client.last_notify.is_none());

        h.client
            .handle_message(message(NOTIFY))
            .expect("a notify should be handled");

        assert_eq!(h.job_receiver.len(), 1, "a notify is one job update");
        let job = h.job_receiver.try_recv().expect("there should be a job");
        assert_eq!(job.pool, test_pool());
        // The job carries what the pool handed out when we subscribed, as the
        // coinbase can only be put back together with both.
        assert_eq!(encode_hex(job.extranonce1.as_ref()), "f11f9113");
        assert_eq!(job.extranonce2_size, 4);
        assert_eq!(job.job.job_id, "job1");
        assert_eq!(job.job.version, HexU32Be(0x20000000));
        assert_eq!(job.job.bits, HexU32Be(0x17031abe));
        assert_eq!(job.job.time, HexU32Be(0x66bca309));
        assert!(job.job.clean_jobs);
        assert_eq!(job.job.merkle_branch.len(), 1);
        assert_eq!(job.time_connected, h.client.time_connected);

        // The client remembers the job, so it knows when the last one came in
        // and can say which job the pool is working on.
        assert!(h.client.time_last_notify.is_some());
        let remembered = h.client.last_notify.clone().expect("a remembered job");
        assert_eq!(remembered.job_id, "job1");
        let reported = IsClient::last_notify(&h.client).expect("the last job is reported");
        assert_eq!(reported.job_id, "job1");
        assert_eq!(reported.version, HexU32Be(0x20000000));
    }

    /// A job that arrives before the pool answered the subscribe is dropped:
    /// the only extranonce the client could record it with is the placeholder
    /// it starts out with, which nobody is mining with.
    #[test]
    fn a_notify_before_the_subscribe_response_is_dropped() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;

        h.client
            .handle_message(message(NOTIFY))
            .expect("a notify should be handled");

        assert!(h.job_receiver.is_empty(), "no job should be recorded");
        // A job we throw away is not a job the pool sent us, so it must not
        // keep the connection alive either.
        assert!(h.client.time_last_notify.is_none());
        assert!(h.client.last_notify.is_none());
        assert!(!h.client.shutting_down);
    }

    /// Handing on the jobs is the whole point of the connection, so a client
    /// whose jobs go nowhere stops rather than reporting the same problem for
    /// every job that comes in.
    #[test]
    fn a_client_whose_jobs_go_nowhere_stops() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");
        h.job_receiver.close();

        h.client
            .handle_message(message(NOTIFY))
            .expect("the notify itself is fine");

        assert!(h.client.shutting_down);
        assert!(
            !h.receiver_shutdown.is_empty(),
            "the shutdown should have been signalled"
        );
        assert!(
            h.receiver_outgoing.is_closed(),
            "the outbound send task should be stopped"
        );
    }

    /// A pool that refused to authorize us will almost always refuse us again.
    /// The client gives up on the connection and has [Client::run] wait before
    /// the caller connects again, rather than knock on the pool every couple
    /// of seconds.
    #[async_std::test]
    async fn a_refused_authorize_gives_up_and_waits_before_trying_again() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .authorize(7, "user".to_string(), "password".to_string())
            .expect("we can authorize once configured");
        assert_eq!(h.client.retry_delay, None);

        h.client
            .parse_message(Ok(r#"{"id":7,"error":null,"result":false}"#.to_string()))
            .await;

        assert!(h.client.shutting_down);
        assert_eq!(h.client.retry_delay, Some(Duration::from_secs(60)));
    }

    #[test]
    fn messages_we_have_nothing_to_do_with_are_accepted() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");

        for line in [
            r#"{"id":null,"method":"mining.set_difficulty","params":[1024]}"#,
            r#"{"id":null,"method":"mining.set_difficulty","params":[0.5]}"#,
            r#"{"id":null,"method":"mining.set_version_mask","params":["1fffe000"]}"#,
        ] {
            h.client
                .handle_message(message(line))
                .unwrap_or_else(|e| panic!("{} should be handled: {}", line, e));
        }

        // None of them changes what we need to build coinbases, and none of
        // them produces a job.
        assert_eq!(encode_hex(h.client.extranonce1.as_ref()), "f11f9113");
        assert_eq!(h.client.extranonce2_size, 4);
        assert_eq!(h.client.status, ClientStatus::Subscribed);
        assert!(h.job_receiver.is_empty());
        assert!(h.receiver_shutdown.is_empty());
    }

    #[test]
    fn authorizing_only_works_once_the_client_is_configured() {
        let mut h = harness();
        let error = h
            .client
            .authorize(5, "user".to_string(), "password".to_string())
            .expect_err("we can not authorize before being configured");
        assert!(matches!(error, Error::IncorrectClientStatus(_)));
        assert_eq!(h.client.id_is_authorize(&5), None);

        h.client.status = ClientStatus::Configured;
        h.client
            .authorize(7, "user".to_string(), "password".to_string())
            .expect("we can authorize once configured");
        assert_eq!(h.client.id_is_authorize(&7), Some("user".to_string()));
        assert!(!h.client.is_authorized(&"user".to_string()));

        h.client
            .handle_message(message(r#"{"id":7,"error":null,"result":true}"#))
            .expect("an authorize response should be handled");
        assert!(h.client.is_authorized(&"user".to_string()));
    }

    /// A pool can answer the one authorize we send as often as it likes.
    /// Remembering every answer would let it grow the client for as long as
    /// the connection is open.
    #[test]
    fn a_replayed_authorize_response_is_remembered_once() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .authorize(7, "user".to_string(), "password".to_string())
            .expect("we can authorize once configured");

        for _ in 0..1000 {
            h.client
                .handle_message(message(r#"{"id":7,"error":null,"result":true}"#))
                .expect("an authorize response should be handled");
        }

        assert!(h.client.is_authorized(&"user".to_string()));
        assert_eq!(
            h.client.authorized,
            vec!["user".to_string()],
            "the user should be remembered once"
        );
    }

    /// Subscribing is only allowed once the client is configured. Being asked
    /// to do it earlier is a mistake we report, not one we wait out.
    #[async_std::test]
    async fn subscribing_before_the_configure_returns() {
        let Harness {
            mut client,
            receiver_outgoing,
            receiver_shutdown,
            job_receiver: _job_receiver,
            sender_incoming: _sender_incoming,
        } = harness();
        assert_eq!(client.status, ClientStatus::Init);

        // Run it elsewhere: a client that waits for a status that can not
        // change would otherwise hang this test instead of failing it.
        let subscribing = task::spawn(async move {
            client.send_subscribe().await;
            client
        });
        let client = async_std::future::timeout(Duration::from_secs(2), subscribing)
            .await
            .expect("send_subscribe should return instead of waiting for a status change");

        assert_eq!(client.status, ClientStatus::Init);
        assert_eq!(client.message_id, 0, "nothing was sent");
        assert!(receiver_outgoing.is_empty());
        assert!(receiver_shutdown.is_empty());
    }

    #[async_std::test]
    async fn a_line_that_is_not_json_is_ignored() {
        let mut h = harness();
        h.client
            .parse_message(Ok("not json at all".to_string()))
            .await;
        h.client.parse_message(Ok(String::new())).await;
        h.client
            .parse_message(Ok(
                r#"{"method":"mining.notify","params":"not an array"}"#.to_string()
            ))
            .await;
        // An empty channel is not a message either.
        h.client
            .parse_message(Err(async_channel::TryRecvError::Empty))
            .await;

        assert!(h.job_receiver.is_empty(), "no job should come out of this");
        assert!(
            h.receiver_shutdown.is_empty(),
            "a line we can not read is no reason to give up on the pool"
        );
        assert!(!h.client.shutting_down);
    }

    /// A message that makes the stratum library panic costs the client its
    /// connection, but not the task that handles the messages. Nothing queued
    /// behind the message is handled with this client any more, and
    /// [Client::run] is asked to wait before the caller connects again: a pool
    /// whose handshake crashes the library would crash it on every connection.
    #[async_std::test]
    async fn a_message_that_crashes_the_library_ends_the_connection() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .handle_message(message(SUBSCRIBE_RESPONSE))
            .expect("a subscribe response should be handled");
        // A job waits behind the message that crashes the library.
        h.sender_incoming
            .try_send(NOTIFY.to_string())
            .expect("the incoming channel should take a line");

        // The library insists on every entry of a merkle branch being 32 bytes
        // long - by unwrapping.
        let short_branch_entry = NOTIFY.replace(
            "00112233445566778899aabbccddeeff0f1e2d3c4b5a69788796a5b4c3d2e1f0",
            "00112233",
        );
        h.client.parse_message(Ok(short_branch_entry)).await;

        assert!(h.client.shutting_down);
        assert_eq!(h.client.retry_delay, Some(Duration::from_secs(30)));
        assert!(
            h.client.receiver_incoming.is_empty(),
            "the job behind the message should not be handled"
        );
        assert!(h.job_receiver.is_empty());
    }

    #[async_std::test]
    async fn an_error_response_is_ignored() {
        let mut h = harness();
        h.client
            .parse_message(Ok(
                r#"{"id":3,"result":null,"error":{"code":-1,"message":"boom","data":null}}"#
                    .to_string(),
            ))
            .await;
        assert!(h.job_receiver.is_empty());
        assert!(h.receiver_shutdown.is_empty());
        assert!(!h.client.shutting_down);
    }

    /// A pool can say no to our authorize with an error instead of a result of
    /// false. Read from a line, a response with an error is an OkResponse like
    /// any other; only a response built in code with an error is an
    /// ErrorResponse. The pool can only send us the first kind, but the client
    /// reads a refusal from either, as a refusal we miss leaves us sitting on
    /// a connection that will never carry a job.
    #[test]
    fn a_refusal_is_read_from_either_kind_of_response() {
        let mut h = harness();
        h.client.status = ClientStatus::Configured;
        h.client
            .authorize(7, "user".to_string(), "password".to_string())
            .expect("we can authorize once configured");

        let refusal = json_rpc::Response {
            id: 7,
            error: Some(json_rpc::JsonRpcError {
                code: 24,
                message: "Unauthorized worker".to_string(),
                data: None,
            }),
            result: serde_json::Value::Null,
        };
        // What a pool sends us, and what the same response becomes in code.
        let from_the_pool = message(
            r#"{"id":7,"error":{"code":24,"message":"Unauthorized worker","data":null},"result":null}"#,
        );
        assert!(matches!(from_the_pool, json_rpc::Message::OkResponse(_)));
        assert!(h.client.is_refused_authorization(&from_the_pool));
        assert!(matches!(
            json_rpc::Message::from(refusal.clone()),
            json_rpc::Message::ErrorResponse(_)
        ));
        assert!(h
            .client
            .is_refused_authorization(&json_rpc::Message::OkResponse(refusal.clone())));
        assert!(h
            .client
            .is_refused_authorization(&json_rpc::Message::ErrorResponse(refusal.clone())));

        // A pool saying yes is no refusal, and neither is an error about
        // something else than the authorize we sent.
        let accepted = json_rpc::Response {
            id: 7,
            error: None,
            result: serde_json::Value::Bool(true),
        };
        assert!(!h
            .client
            .is_refused_authorization(&json_rpc::Message::OkResponse(accepted.clone())));
        assert!(!h
            .client
            .is_refused_authorization(&json_rpc::Message::ErrorResponse(accepted)));
        let about_something_else = json_rpc::Response { id: 99, ..refusal };
        assert!(!h
            .client
            .is_refused_authorization(&json_rpc::Message::ErrorResponse(about_something_else)));
        // A job is not an answer to anything we sent.
        assert!(!h.client.is_refused_authorization(&message(NOTIFY)));
    }

    /// The timeouts the client runs with when a pool does not ask for a
    /// shorter connection lifetime.
    fn default_timeouts() -> (u32, Duration) {
        (
            STRATUM_CONNECTION_MAX_LIFETIME_SECONDS,
            Duration::from_secs(STRATUM_JOB_TIMEOUT_SECONDS),
        )
    }

    #[test]
    fn a_young_connection_with_fresh_jobs_stays_open() {
        let (max_lifetime, job_timeout) = default_timeouts();
        assert_eq!(
            should_disconnect(TimeDelta::zero(), max_lifetime, None, job_timeout),
            None
        );
        assert_eq!(
            should_disconnect(
                TimeDelta::seconds(300),
                max_lifetime,
                Some(Duration::from_secs(10)),
                job_timeout
            ),
            None
        );
        // Being exactly at a limit is not being past it.
        assert_eq!(
            should_disconnect(
                TimeDelta::seconds(590),
                max_lifetime,
                Some(Duration::from_secs(60)),
                job_timeout
            ),
            None
        );
    }

    #[test]
    fn a_connection_that_is_too_old_is_closed() {
        let (max_lifetime, job_timeout) = default_timeouts();
        assert_eq!(
            should_disconnect(TimeDelta::seconds(591), max_lifetime, None, job_timeout),
            Some(DisconnectReason::MaxLifetime)
        );
        // A pool can ask for a shorter lifetime than the default.
        assert_eq!(
            should_disconnect(TimeDelta::seconds(2), 1, None, job_timeout),
            Some(DisconnectReason::MaxLifetime)
        );
        // When both reasons apply, the age of the connection is the one reported.
        assert_eq!(
            should_disconnect(
                TimeDelta::seconds(591),
                max_lifetime,
                Some(Duration::from_secs(600)),
                job_timeout
            ),
            Some(DisconnectReason::MaxLifetime)
        );
    }

    #[test]
    fn a_connection_without_new_jobs_is_closed() {
        let (max_lifetime, job_timeout) = default_timeouts();
        assert_eq!(
            should_disconnect(
                TimeDelta::seconds(100),
                max_lifetime,
                Some(Duration::from_secs(61)),
                job_timeout
            ),
            Some(DisconnectReason::JobTimeout)
        );
        // As long as no job has arrived at all we wait: the handshake with the
        // pool may still be going on.
        assert_eq!(
            should_disconnect(TimeDelta::seconds(300), max_lifetime, None, job_timeout),
            None
        );
    }

    /// The connection to the pool is gone, so the client has to be shut down.
    /// Another task may well be working with the client at that moment, which
    /// must not keep the shutdown from happening.
    #[async_std::test]
    async fn the_client_is_shut_down_even_while_it_is_busy() {
        let Harness {
            client,
            receiver_outgoing,
            receiver_shutdown,
            job_receiver: _job_receiver,
            sender_incoming: _sender_incoming,
        } = harness();
        let client = Arc::new(Mutex::new(client));

        // Somebody else is working with the client right now ...
        let busy = client.lock().await;
        let shutting_down = task::spawn({
            let client = client.clone();
            async move { Client::shut_down_shared(&client).await }
        });
        // ... and hands it over a moment later. Until then the shutdown has to
        // wait, it can not have happened yet.
        task::sleep(Duration::from_millis(100)).await;
        assert!(
            receiver_shutdown.is_empty(),
            "the shutdown should wait while somebody else holds the client"
        );
        drop(busy);

        async_std::future::timeout(Duration::from_secs(5), shutting_down)
            .await
            .expect("the shutdown should go through once the client is free again");

        assert!(
            !receiver_shutdown.is_empty(),
            "the shutdown should have been signalled"
        );
        assert!(
            receiver_outgoing.is_closed(),
            "the outbound send task should be stopped"
        );
        assert!(client.lock().await.shutting_down);
    }

    #[async_std::test]
    async fn every_message_gets_its_own_id() {
        let mut h = harness();
        assert_eq!(h.client.message_id, 0);

        h.client.send_configure().await;
        assert_eq!(h.client.message_id, 1);
        h.client.send_subscribe().await;
        assert_eq!(h.client.message_id, 2);
        h.client.send_authorize().await;
        assert_eq!(h.client.message_id, 3);

        assert_eq!(
            sent_requests(&h.receiver_outgoing),
            vec![
                (0, "mining.configure".to_string()),
                (1, "mining.subscribe".to_string()),
                (2, "mining.authorize".to_string()),
            ]
        );
    }

    /// A pool can send us a line of any length, and a log is no place for a
    /// line of tens of kilobytes. The shortened line keeps the beginning of
    /// the line and says how long the whole line was, so the log still tells
    /// what came in.
    #[test]
    fn a_line_from_a_pool_is_shortened_for_the_log() {
        assert_eq!(shortened(""), "");
        assert_eq!(shortened("a line of a pool"), "a line of a pool");

        // A line of as many characters as we log is handed on as it is.
        let at_the_limit = "x".repeat(LOGGED_LINE_LIMIT);
        assert_eq!(shortened(&at_the_limit), at_the_limit);

        // One character more and the line is cut, with the length of the
        // whole line next to it.
        let over_the_limit = "x".repeat(LOGGED_LINE_LIMIT + 1);
        assert_eq!(
            shortened(&over_the_limit),
            format!(
                "{}... ({} bytes in total)",
                at_the_limit,
                LOGGED_LINE_LIMIT + 1
            )
        );

        // What we log has to be a line of its own, so a line is cut between
        // two characters and never in the middle of one - a character can
        // take more than one byte.
        let two_byte_characters = "ü".repeat(LOGGED_LINE_LIMIT + 10);
        assert_eq!(
            shortened(&two_byte_characters),
            format!(
                "{}... ({} bytes in total)",
                "ü".repeat(LOGGED_LINE_LIMIT),
                two_byte_characters.len()
            )
        );
        let four_byte_characters = "🧊".repeat(LOGGED_LINE_LIMIT + 10);
        assert_eq!(
            shortened(&four_byte_characters),
            format!(
                "{}... ({} bytes in total)",
                "🧊".repeat(LOGGED_LINE_LIMIT),
                four_byte_characters.len()
            )
        );
    }
}
