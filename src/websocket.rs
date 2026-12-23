use crate::types::JobUpdate;
use crate::types::JobUpdateJson;
use async_broadcast::broadcast;
use async_channel::Receiver;
use async_std::sync::Arc;
use async_std::sync::RwLock;
use async_std::task;
use log::{debug, error, info, warn};
use std::collections::BTreeMap;
use std::net::TcpListener;
use tungstenite::accept;

/// Binds a websocket server to the given address and sends all jobs it
/// receives to the connected websocket clients.
pub async fn websocket_sender_task(receiver: Receiver<JobUpdate<'static>>, ws_addr: &str) {
    info!("Starting websocket server on {}", ws_addr);
    let listener = match TcpListener::bind(ws_addr) {
        Ok(l) => l,
        Err(e) => {
            error!("Could not start websocket server on {}: {}", ws_addr, e);
            return;
        }
    };
    websocket_sender_task_with_listener(receiver, listener).await
}

/// Sends all jobs it receives to the clients connecting to the already bound
/// listener. Tests use this to listen on a port picked by the operating
/// system.
pub async fn websocket_sender_task_with_listener(
    receiver: Receiver<JobUpdate<'static>>,
    listener: TcpListener,
) {
    // a broadcast channel is used to fan-out the jobs to all websocket
    // subscribers. One 'inactive' receiver is just used for cloning new
    // broadcast receivers. The sender overflows to make sure we allways
    // empty the websocket_receiver channel, even when no active websocket
    // connections are avaliable.
    let (mut sender, broadcast_receiver) = broadcast(10);
    let inactive_broadcast_receiver = broadcast_receiver.deactivate();
    sender.set_overflow(true);
    let recent_jobs: BTreeMap<String, JobUpdate> = BTreeMap::new();
    let recent_jobs_rwl_arc = Arc::new(RwLock::new(recent_jobs));

    let recent_jobs_write = recent_jobs_rwl_arc.clone();
    task::spawn(async move {
        loop {
            let job = receiver.recv().await.unwrap();
            {
                // store the most recent job in a map to be able to send
                // it to newly connecting clients
                let mut recent_jobs_ = recent_jobs_write.write().await;
                recent_jobs_.insert(job.pool.name.clone(), job.clone());
            }
            if sender.receiver_count() > 0 {
                sender.broadcast(job.clone()).await.unwrap();
                debug!(
                    "broadcast new job by '{}' to {} websocket thread(s)",
                    job.pool.name,
                    sender.receiver_count()
                );
            }
        }
    });

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let mut r = inactive_broadcast_receiver.clone().activate();
                let recent_jobs_read = recent_jobs_rwl_arc.clone();
                task::spawn(async move {
                    match accept(stream) {
                        Ok(mut websocket) => {
                            debug!(
                                "Accepted new websocket connection: connections={}",
                                r.receiver_count()
                            );

                            // send recent jobs when websocket is opened
                            {
                                let recent_jobs_ = recent_jobs_read.read().await;
                                for job in recent_jobs_.values() {
                                    // TODO: deduplicate sending jobs into websocket code
                                    match serde_json::to_string::<JobUpdateJson>(
                                        &job.clone().into(),
                                    ) {
                                        Ok(msg) => {
                                            if let Err(e) =
                                                websocket.send(tungstenite::Message::Text(msg))
                                            {
                                                debug!("Could not send '{}' job update to websocket: {}. Connection probably closed.", job.pool.name, e);
                                                // Try our best to close and flush the websocket. If we can't,
                                                // we can't..
                                                let _ = websocket.close(None);
                                                let _ = websocket.flush();
                                                break;
                                            }
                                        }
                                        Err(e) => {
                                            warn!(
                                                "Could not serialize JobUpdateJson to JSON: {}",
                                                e
                                            )
                                        }
                                    }
                                }
                            }

                            // continuesly send new jobs
                            loop {
                                let job = match r.recv().await {
                                    Ok(j) => j,
                                    Err(e) => {
                                        warn!(
                                            "Could not receive broadcast-job for websocket: {}",
                                            e
                                        );
                                        break;
                                    }
                                };
                                // TODO: deduplicate sending jobs into websocket code
                                match serde_json::to_string::<JobUpdateJson>(&job.clone().into()) {
                                    Ok(msg) => {
                                        if let Err(e) =
                                            websocket.send(tungstenite::Message::Text(msg))
                                        {
                                            debug!("Could not send '{}' job update to websocket: {}. Connection probably closed.", job.pool.name, e);
                                            // Try our best to close and flush the websocket. If we can't,
                                            // we can't..
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        warn!("Could not serialize JobUpdateJson to JSON: {}", e)
                                    }
                                }
                            }
                            let _ = websocket.close(None);
                            let _ = websocket.flush();
                        }
                        Err(e) => {
                            warn!("Failed to open websocket on incoming connection: {}", e);
                        }
                    }
                });
            }
            Err(e) => {
                warn!("Failed to accept incomming TCP connection: {}", e);
            }
        }
    }
}
