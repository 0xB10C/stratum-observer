use crate::types::JobUpdate;
use crate::types::JobUpdateJson;
use async_broadcast::broadcast;
use async_broadcast::Receiver as JobBroadcastReceiver;
use async_broadcast::{InactiveReceiver, RecvError, TrySendError};
use async_channel::Receiver;
use async_std::sync::Arc;
use async_std::sync::RwLock;
use async_std::task;
use log::{debug, info, warn};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tungstenite::{accept, WebSocket};

/// How long a client may take to open the websocket, counted from the moment
/// its thread starts. The server listens to a client only to open the
/// websocket and throws away what it sends later, so this is all the time a
/// client gets to say something. A
/// client that opens a TCP connection and then stays quiet, or that sends its
/// request a byte at a time, is hung up on once this time is up.
const HANDSHAKE_TIME_LIMIT: Duration = Duration::from_secs(10);

/// How long a single send to a client may go without the connection taking
/// any of it. A client that stops reading fills up the buffers of its
/// connection, and is hung up on once a send has waited this long. A client
/// that keeps reading, however slowly, is not.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client may go without being sent anything before the server
/// pings it. Once the websocket is open, the server notices that a client
/// went away only when sending to it fails, and the first send after the
/// client went away still goes through. When no jobs come in, say because the
/// pools cannot be reached, a client that went away would keep its thread and
/// its connection for good. A ping is sent like a job, under the same write
/// timeout, and a client that is still there answers it, which browsers do on
/// their own. Before every ping, the server checks whether the client closed
/// the connection, so a client that did is noticed at the next ping at the
/// latest, and one that vanished without closing it once a ping or a job
/// cannot be sent.
const CLIENT_PING_INTERVAL: Duration = Duration::from_secs(30);

/// How many new jobs the server keeps for a client that has not been sent
/// them yet. A client that falls further behind than this is sent the latest
/// job of every pool again, or hung up on if it fell behind before it was
/// sent a single new job.
///
/// At a new block, every pool sends a job within about a second, while a
/// client that just connected may still be being sent the latest job of every
/// pool, which takes a while over a slow connection. So this is comfortably
/// more than one job from every pool, of which there are around thirty. All
/// clients share the one queue, so this many jobs in total is all the memory
/// it takes, not this many per client.
pub const JOB_QUEUE_CAPACITY: usize = 128;

/// The job every pool sent last. Every client gets them when it connects.
type RecentJobs = Arc<RwLock<BTreeMap<String, JobUpdate<'static>>>>;

/// How many clients may be connected at the same time. Every one of them
/// needs a thread and a file descriptor, so their number is capped to keep
/// the machine from running out of either.
///
/// The cap protects the server, not the place of any one client. The
/// connections are not told apart by where they come from, so whoever opens
/// this many of them keeps everybody else out for as long as they hold them:
/// a connection that never opens the websocket holds its place for up to
/// [`HANDSHAKE_TIME_LIMIT`], but one that opened it and then stops reading
/// holds it until the buffers of the connection are full and a send times
/// out, which takes a while with a few jobs a second, and one that keeps
/// reading, however slowly, holds it for as long as it likes. One that went
/// away holds its place until the server notices: if it closed the
/// connection, at the next ping at the latest, which comes once it has not
/// been sent anything for [`CLIENT_PING_INTERVAL`], and if it vanished without
/// closing it, once sending to it fails.
pub const MAX_CLIENT_CONNECTIONS: usize = 256;

/// How often at most the log says that new connections are hung up on
/// because too many clients are connected. A flood of connections would
/// otherwise flood the log, too.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Counts a client against the limit of clients connected at the same time.
/// Dropping it counts the client out again, which happens whichever way the
/// client's thread ends, a panic included.
struct ClientSlot(Arc<AtomicUsize>);

impl ClientSlot {
    /// Counts a client in, as long as fewer than `max_clients` are counted
    /// already. Only the task accepting the connections hands out slots, so
    /// no more than `max_clients` of them are held at a time. The count
    /// itself goes one over for a moment while a slot is refused.
    fn take(connections: &Arc<AtomicUsize>, max_clients: usize) -> Option<ClientSlot> {
        // The slot counts itself out again when it is dropped, which is also
        // what happens when the limit turns out to be reached.
        let slot = ClientSlot(connections.clone());
        if connections.fetch_add(1, Ordering::SeqCst) >= max_clients {
            None
        } else {
            Some(slot)
        }
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The connections hung up on because too many clients were connected,
/// since the log last said so.
#[derive(Default)]
struct Refusals {
    count: usize,
    last_logged: Option<Instant>,
}

impl Refusals {
    /// Counts a connection that is hung up on, and says so in the log at
    /// most once per [`REFUSAL_LOG_INTERVAL`].
    fn log(&mut self, max_clients: usize) {
        self.count += 1;
        if self
            .last_logged
            .is_some_and(|logged| logged.elapsed() < REFUSAL_LOG_INTERVAL)
        {
            debug!(
                "Hanging up on a new websocket connection: {} clients are connected already",
                max_clients
            );
            return;
        }
        warn!(
            "Hanging up on new websocket connections: {} clients are connected already. Hung up on {} connection(s) since this was last said",
            max_clients, self.count
        );
        self.count = 0;
        self.last_logged = Some(Instant::now());
    }
}

/// The connection to a client, with a deadline for reading from it.
///
/// A read timeout alone only limits every single read, and a client that
/// sends its request a byte at a time, each a little before the timeout,
/// never runs into it. So before every read, the timeout is cut down to the
/// time left until the deadline.
struct ClientConnection {
    stream: TcpStream,
    read_deadline: Instant,
}

impl ClientConnection {
    /// Takes over a connection that may be read from for the given time.
    fn new(stream: TcpStream, read_time_limit: Duration) -> ClientConnection {
        ClientConnection {
            stream,
            read_deadline: Instant::now() + read_time_limit,
        }
    }

    /// Reads and throws away what the client has sent, as much of it as can
    /// be read without waiting. Returns false if the client has closed the
    /// connection, or the connection failed.
    ///
    /// Once the websocket is open, all a client sends are the answers to the
    /// pings, and the server has no use for them. Left unread, they would
    /// pile up in the connection, and closing a connection that holds unread
    /// data resets it, which can throw away what the server sent last.
    fn discard_incoming(&mut self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut buf = [0u8; 4096];
        let mut open = true;
        // At most this much in one go, so that a client that keeps sending
        // cannot keep the thread busy. What is left stays in the connection
        // until the next time.
        for _ in 0..16 {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    open = false;
                    break;
                }
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    open = false;
                    break;
                }
            }
        }
        self.stream.set_nonblocking(false).is_ok() && open
    }
}

impl Read for ClientConnection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.read_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client took too long to open the websocket",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for ClientConnection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Serializes a job and sends it into the websocket. Returns false if the job
/// could not be sent, which usually means the connection is gone.
fn send_job(websocket: &mut WebSocket<ClientConnection>, job: &JobUpdate) -> bool {
    let msg = match serde_json::to_string::<JobUpdateJson>(&job.clone().into()) {
        Ok(msg) => msg,
        Err(e) => {
            warn!("Could not serialize JobUpdateJson to JSON: {}", e);
            // A job we can't serialize is skipped, the connection is still fine.
            return true;
        }
    };
    if let Err(e) = websocket.send(tungstenite::Message::Text(msg)) {
        debug!(
            "Could not send '{}' job update to websocket: {}. Connection probably closed.",
            job.pool.name, e
        );
        return false;
    }
    true
}

/// Waits for the next job, but for no longer than `limit`. Returns nothing if
/// none came in by then.
///
/// The client's thread is parked while it waits, instead of waiting on a
/// timer of the async runtime. Clients come and go in great numbers, and the
/// timers of all of them would go through the one thread that drives the
/// runtime's timers and connections, which the jobs coming in depend on, too.
/// With hundreds of thousands of clients coming and going, that held up the
/// jobs for seconds.
fn next_job_within(
    jobs: &mut JobBroadcastReceiver<JobUpdate<'static>>,
    limit: Duration,
) -> Option<Result<JobUpdate<'static>, RecvError>> {
    /// Wakes the waiting thread up once a job may have come in.
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let deadline = Instant::now() + limit;
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut next_job = std::pin::pin!(jobs.recv());
    loop {
        if let Poll::Ready(job) = next_job.as_mut().poll(&mut context) {
            return Some(job);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        // Waking up early, with or without a job, only means polling again.
        std::thread::park_timeout(left);
    }
}

/// Checks on a client that has not been sent anything for a while: throws
/// away what it sent meanwhile and pings it. Returns false if the client is
/// gone, like [`send_job`].
fn ping(websocket: &mut WebSocket<ClientConnection>) -> bool {
    if !websocket.get_mut().discard_incoming() {
        debug!("A websocket client closed the connection");
        return false;
    }
    if let Err(e) = websocket.send(tungstenite::Message::Ping(Vec::new())) {
        debug!(
            "Could not ping websocket client: {}. Connection probably closed.",
            e
        );
        return false;
    }
    true
}

/// Sends the jobs one after the other. Returns false as soon as one could not
/// be sent, like [`send_job`].
fn send_jobs(websocket: &mut WebSocket<ClientConnection>, jobs: &[JobUpdate]) -> bool {
    jobs.iter().all(|job| send_job(websocket, job))
}

/// Subscribes a client to the new jobs and copies out the most recent job of
/// every pool, both while holding the lock that the task reading the jobs
/// holds while it stores a job and hands it on. So every job is either among
/// the copied ones or comes through the subscription, never both, and as long
/// as the client keeps up, never neither.
fn subscribe(
    new_jobs: &InactiveReceiver<JobUpdate<'static>>,
    recent_jobs: &RecentJobs,
) -> (
    JobBroadcastReceiver<JobUpdate<'static>>,
    Vec<JobUpdate<'static>>,
) {
    let recent_jobs_ = task::block_on(recent_jobs.read());
    (
        new_jobs.activate_cloned(),
        recent_jobs_.values().cloned().collect(),
    )
}

/// Opens the websocket on an incoming connection and sends the jobs to the
/// client until it goes away.
///
/// Both the handshake and the sending block, so this runs on a thread of its
/// own. On the threads the async tasks run on, a client that sends nothing or
/// stops reading would hold up everything else: the other clients, the pool
/// connections, the database writer and the jobs coming in.
fn serve_client(
    stream: TcpStream,
    new_jobs: InactiveReceiver<JobUpdate<'static>>,
    recent_jobs: RecentJobs,
    // Holding on to the slot until this function ends counts the client
    // against the limit for as long as it is connected.
    _slot: ClientSlot,
    ping_interval: Duration,
) {
    // Without the write timeout and the deadline for the handshake, a client
    // that stays quiet or stops reading keeps the thread and the connection
    // for as long as it likes.
    if let Err(e) = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT)) {
        warn!(
            "Could not set a write timeout on an incoming connection: {}",
            e
        );
        return;
    }
    let connection = ClientConnection::new(stream, HANDSHAKE_TIME_LIMIT);

    let mut websocket = match accept(connection) {
        Ok(websocket) => websocket,
        Err(e) => {
            // Anyone can open connections that never become a websocket, so
            // this is not worth a warning.
            debug!("Failed to open websocket on incoming connection: {}", e);
            return;
        }
    };

    // The client is subscribed only now that the websocket is open. New jobs
    // pile up for a subscribed client until it is sent them, and a client
    // still opening the websocket could fall behind on them before it is
    // sent a single one.
    let (mut jobs, recent_jobs_snapshot) = subscribe(&new_jobs, &recent_jobs);
    debug!(
        "Accepted new websocket connection: connections={}",
        jobs.receiver_count()
    );

    // Send the jobs the client missed before it connected. They were copied
    // out of the map and the lock was let go of before sending: the task that
    // reads the jobs needs it for every job, and a client that keeps reading,
    // however slowly, would hold it up for as long as it likes, one that stops
    // reading until a send times out.
    if !send_jobs(&mut websocket, &recent_jobs_snapshot) {
        close_websocket(&mut websocket);
        return;
    }

    // Whether the client was sent a new job since it connected or was last
    // brought up to date after falling behind. Both send it the latest job of
    // every pool.
    let mut kept_up = false;
    // Send the new jobs as they come in. When none comes in for a while, the
    // client is pinged instead, so that one that went away is noticed even
    // then.
    loop {
        match next_job_within(&mut jobs, ping_interval) {
            Some(Ok(job)) => {
                if !send_job(&mut websocket, &job) {
                    break;
                }
                kept_up = true;
            }
            // The client did not keep up, and new jobs it had not been sent
            // yet were thrown away to make room. The page shows the latest job
            // of every pool, and a pool whose job was thrown away would keep
            // showing an older one there until it sends again. So the client
            // is brought up to date instead: subscribed anew and sent the
            // latest job of every pool again, the same way as when it
            // connected.
            //
            // Falling behind takes more than the JOB_QUEUE_CAPACITY jobs the
            // server keeps for a client, so this happens at most once per that
            // many jobs coming in. A client that falls behind before it was
            // sent a single new job since it connected or was last brought up
            // to date missed that many jobs while it was being sent the latest
            // job of every pool. Bringing it up to date again would likely end
            // the same way, so it is hung up on instead of being brought up to
            // date over and over. One that stops reading altogether is hung up
            // on once a send times out.
            Some(Err(RecvError::Overflowed(missed))) => {
                if !kept_up {
                    debug!(
                        "A websocket client fell behind before it was sent a single new job, hanging up on it"
                    );
                    break;
                }
                debug!(
                    "A websocket client did not keep up and missed {} job update(s), sending it the latest job of every pool again",
                    missed
                );
                let (resubscribed, recent_jobs_snapshot) = subscribe(&new_jobs, &recent_jobs);
                jobs = resubscribed;
                kept_up = false;
                if !send_jobs(&mut websocket, &recent_jobs_snapshot) {
                    break;
                }
            }
            Some(Err(RecvError::Closed)) => {
                debug!("No more jobs for the websocket clients, closing the connection");
                break;
            }
            None => {
                if !ping(&mut websocket) {
                    break;
                }
            }
        }
    }

    close_websocket(&mut websocket);
}

/// Tries its best to close and flush the websocket. If we can't, we can't..
fn close_websocket(websocket: &mut WebSocket<ClientConnection>) {
    websocket.get_mut().discard_incoming();
    let _ = websocket.close(None);
    let _ = websocket.flush();
}

/// Binds a websocket server to the given address and sends all jobs it
/// receives to the connected websocket clients. Hands back the error when the
/// address cannot be used, so the caller can say so and stop.
pub async fn websocket_sender_task(
    receiver: Receiver<JobUpdate<'static>>,
    ws_addr: &str,
) -> Result<(), std::io::Error> {
    info!("Starting websocket server on {}", ws_addr);
    let listener = TcpListener::bind(ws_addr)?;
    websocket_sender_task_with_listener(receiver, listener).await;
    Ok(())
}

/// Sends all jobs it receives to the clients connecting to the already bound
/// listener. Tests use this to listen on a port picked by the operating
/// system.
pub async fn websocket_sender_task_with_listener(
    receiver: Receiver<JobUpdate<'static>>,
    listener: TcpListener,
) {
    websocket_sender_task_with_listener_and_limit(receiver, listener, MAX_CLIENT_CONNECTIONS).await
}

/// The same, with the number of clients that may be connected at the same
/// time given instead of taken from [`MAX_CLIENT_CONNECTIONS`]. Tests use
/// this to reach the limit without opening hundreds of connections.
pub async fn websocket_sender_task_with_listener_and_limit(
    receiver: Receiver<JobUpdate<'static>>,
    listener: TcpListener,
    max_clients: usize,
) {
    // a broadcast channel is used to fan-out the jobs to all websocket
    // subscribers. One 'inactive' receiver is just used for cloning new
    // broadcast receivers. The sender overflows to make sure we allways
    // empty the websocket_receiver channel, even when no active websocket
    // connections are avaliable.
    let (mut sender, broadcast_receiver) = broadcast(JOB_QUEUE_CAPACITY);
    let inactive_broadcast_receiver = broadcast_receiver.deactivate();
    sender.set_overflow(true);
    let recent_jobs: BTreeMap<String, JobUpdate<'static>> = BTreeMap::new();
    let recent_jobs_rwl_arc: RecentJobs = Arc::new(RwLock::new(recent_jobs));

    let recent_jobs_write = recent_jobs_rwl_arc.clone();
    task::spawn(async move {
        loop {
            let job = match receiver.recv().await {
                Ok(job) => job,
                Err(e) => {
                    info!("Stopped reading jobs for the websocket clients: {}", e);
                    return;
                }
            };
            let handed_on = {
                // Store the most recent job in a map to be able to send it to
                // newly connecting clients, and hand it to the clients that
                // are already connected.
                //
                // Both happen while holding the lock, because a client is
                // subscribed and given the recent jobs while holding it too.
                // That way a job either makes it into the jobs a connecting
                // client is given, or it reaches that client as a new job, but
                // never both, and as long as the client keeps up, never
                // neither.
                //
                // Handing the job on must not wait while the lock is held.
                // With nobody subscribed, the sender would wait for somebody
                // to be, and as a client is only subscribed while holding the
                // lock, that wait would last for good. So the job is only
                // handed on if that can be done right away: the sender throws
                // away the oldest job instead of waiting for a slow client,
                // and a job that comes in while nobody is subscribed is not
                // handed to anybody.
                let mut recent_jobs_ = recent_jobs_write.write().await;
                recent_jobs_.insert(job.pool.name.clone(), job.clone());
                sender.try_broadcast(job.clone())
            };
            match handed_on {
                Ok(_) => debug!(
                    "broadcast new job by '{}' to {} websocket thread(s)",
                    job.pool.name,
                    sender.receiver_count()
                ),
                Err(TrySendError::Inactive(_)) => (),
                Err(e) => warn!(
                    "Could not broadcast the job by '{}' to the websocket thread(s): {}",
                    job.pool.name, e
                ),
            }
        }
    });

    // Waiting for a new connection blocks, so it happens on a thread of its
    // own. Otherwise it would block one of the threads the async tasks run on.
    let (stream_sender, stream_receiver) = async_channel::unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if stream_sender.send_blocking(stream).is_err() {
                        debug!("Nobody handles new websocket connections anymore, stop listening");
                        return;
                    }
                }
                Err(e) => {
                    warn!("Failed to accept incomming TCP connection: {}", e);
                }
            }
        }
    });

    let connections = Arc::new(AtomicUsize::new(0));
    let mut refusals = Refusals::default();
    while let Ok(stream) = stream_receiver.recv().await {
        let slot = match ClientSlot::take(&connections, max_clients) {
            Some(slot) => slot,
            None => {
                refusals.log(max_clients);
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            }
        };
        let new_jobs = inactive_broadcast_receiver.clone();
        let recent_jobs_read = recent_jobs_rwl_arc.clone();
        // Handing the connection over to a thread of its own is all that
        // happens here. Everything a client needs blocks, and none of it may
        // run on the threads the async tasks run on.
        if let Err(e) = std::thread::Builder::new()
            .name("websocket-client".to_string())
            .spawn(move || {
                serve_client(
                    stream,
                    new_jobs,
                    recent_jobs_read,
                    slot,
                    CLIENT_PING_INTERVAL,
                )
            })
        {
            // The slot was dropped together with the thread that never
            // started, so the client is counted out again.
            warn!("Could not start a thread for a new websocket client: {}", e);
        }
    }
    info!("Stopped accepting websocket connections");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client that sends its request a byte at a time never lets a single
    /// read time out, but runs into the deadline all the same.
    #[test]
    fn test_a_client_sending_its_request_bit_by_bit_runs_out_of_time() {
        const TIME_LIMIT: Duration = Duration::from_millis(500);
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
        let addr = listener.local_addr().expect("the port that was picked");

        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connecting should work");
            // A request that never ends: the last header goes on and on, a
            // byte every 50 milliseconds, for ten times the time limit.
            if stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nX-Slow: ")
                .is_err()
            {
                return;
            }
            let end = Instant::now() + 10 * TIME_LIMIT;
            while Instant::now() < end {
                if stream.write_all(b"a").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let (stream, _) = listener.accept().expect("the client should connect");
        let start = Instant::now();
        let result = accept(ClientConnection::new(stream, TIME_LIMIT));
        let took = start.elapsed();
        assert!(
            result.is_err(),
            "a request that never ends cannot open a websocket"
        );
        assert!(
            took < 4 * TIME_LIMIT,
            "the client should have been given up on after {:?}, not after {:?}",
            TIME_LIMIT,
            took
        );
        // Hanging up ends the client, too.
        drop(result);
        let _ = client.join();
    }

    /// How often the clients in the tests below are pinged.
    const PING_INTERVAL: Duration = Duration::from_millis(100);
    /// How long a test waits for something that should take a few pings.
    const WAIT: Duration = Duration::from_secs(5);

    /// Takes in the next connection on the listener and serves it on a thread
    /// of its own, the way the server does, but pinging the client every
    /// [`PING_INTERVAL`]. The client is counted in `connections` while it is
    /// served.
    fn serve_next_client(
        listener: &TcpListener,
        new_jobs: &async_broadcast::InactiveReceiver<JobUpdate<'static>>,
        recent_jobs: &RecentJobs,
        connections: &Arc<AtomicUsize>,
    ) -> std::thread::JoinHandle<()> {
        let (stream, _) = listener.accept().expect("the client should connect");
        let new_jobs = new_jobs.clone();
        let recent_jobs = recent_jobs.clone();
        let slot = ClientSlot::take(connections, usize::MAX).expect("there is no limit");
        std::thread::spawn(move || serve_client(stream, new_jobs, recent_jobs, slot, PING_INTERVAL))
    }

    /// Opens a websocket to the address.
    fn open_websocket(addr: std::net::SocketAddr) -> WebSocket<TcpStream> {
        let stream = TcpStream::connect(addr).expect("connecting should work");
        // A server that never answers fails the test instead of hanging it.
        stream
            .set_read_timeout(Some(WAIT))
            .expect("a read timeout on the connection");
        let (websocket, _) = tungstenite::client(format!("ws://{}", addr), stream)
            .expect("opening the websocket should work");
        websocket
    }

    /// Clients that opened the websocket and went away again are let go of,
    /// even when no job comes in at all, like while the pools cannot be
    /// reached. Noticed only once sending a job to them fails, they would keep
    /// their threads, and their places among the clients served at once, for
    /// good then. A client that stays is kept all the same.
    #[test]
    fn test_clients_that_left_are_let_go_of_without_any_job() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
        let addr = listener.local_addr().expect("the port that was picked");
        // No job is ever sent, but the channel stays open all the while.
        let (sender, receiver) = broadcast::<JobUpdate<'static>>(10);
        let new_jobs = receiver.deactivate();
        let recent_jobs: RecentJobs = Arc::new(RwLock::new(BTreeMap::new()));
        let connections = Arc::new(AtomicUsize::new(0));

        // A client that stays and reads what it is sent, which answers the
        // pings, too.
        let (pings_sender, pings) = std::sync::mpsc::channel();
        let staying_client = std::thread::spawn(move || {
            let mut websocket = open_websocket(addr);
            while let Ok(message) = websocket.read() {
                if message.is_ping() && pings_sender.send(()).is_err() {
                    return;
                }
            }
        });
        let staying = serve_next_client(&listener, &new_jobs, &recent_jobs, &connections);

        // Clients that open the websocket and hang up right away.
        let leaving: Vec<std::thread::JoinHandle<()>> = (0..3)
            .map(|_| {
                let client = std::thread::spawn(move || drop(open_websocket(addr)));
                let thread = serve_next_client(&listener, &new_jobs, &recent_jobs, &connections);
                client.join().expect("the client should not panic");
                thread
            })
            .collect();

        let start = Instant::now();
        while !leaving.iter().all(|thread| thread.is_finished()) {
            assert!(
                start.elapsed() < WAIT,
                "the server should let go of the clients that went away"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // And they are counted out again, so their places are free.
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "only the client that stays should be counted"
        );

        // The client that stays is pinged over and over and still served.
        let start = Instant::now();
        for _ in 0..5 {
            pings
                .recv_timeout(WAIT.saturating_sub(start.elapsed()))
                .expect("the client that stays should be pinged");
        }
        assert!(
            !staying.is_finished(),
            "the server should keep serving the client that stays"
        );

        // Closing the channel ends the client that stays, too.
        drop(sender);
        let start = Instant::now();
        while !staying.is_finished() {
            assert!(
                start.elapsed() < WAIT,
                "the server should stop serving the client once the channel is closed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        staying.join().expect("serving the client should not panic");
        staying_client
            .join()
            .expect("the client that stays should not panic");
    }

    /// The server side of a new connection on a free port, and the client.
    fn connection_and_client() -> (ClientConnection, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding a free port should work");
        let addr = listener.local_addr().expect("the port that was picked");
        let client = TcpStream::connect(addr).expect("connecting should work");
        let (stream, _) = listener.accept().expect("the client should connect");
        (ClientConnection::new(stream, WAIT), client)
    }

    /// Throwing away what a client sent tells a client that is still there
    /// apart from one that closed or reset the connection. Pinging it would
    /// only notice the connection is gone a ping later.
    #[test]
    fn test_throwing_away_what_a_client_sent_tells_whether_it_is_there() {
        let (mut connection, mut client) = connection_and_client();
        client.write_all(b"pong").expect("the client should send");
        std::thread::sleep(Duration::from_millis(100));
        assert!(connection.discard_incoming(), "the client is still there");
        drop(client);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!connection.discard_incoming(), "the client closed");

        // Closing a connection with data left unread on it resets it.
        let (mut connection, client) = connection_and_client();
        connection
            .stream
            .write_all(b"ping")
            .expect("the server should send");
        std::thread::sleep(Duration::from_millis(100));
        drop(client);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !connection.discard_incoming(),
            "the client reset the connection"
        );
    }

    /// Only the first client hung up on in a while is mentioned as a warning.
    /// The ones after it are counted, and the count goes into the next one.
    #[test]
    fn test_clients_hung_up_on_are_counted_until_the_next_warning() {
        let mut refusals = Refusals::default();
        refusals.log(1);
        assert_eq!(refusals.count, 0, "the first one should be warned about");
        refusals.log(1);
        refusals.log(1);
        assert_eq!(refusals.count, 2, "the ones soon after should be counted");
        refusals.last_logged = Instant::now().checked_sub(REFUSAL_LOG_INTERVAL);
        refusals.log(1);
        assert_eq!(
            refusals.count, 0,
            "a while later they should be warned about"
        );
    }
}
