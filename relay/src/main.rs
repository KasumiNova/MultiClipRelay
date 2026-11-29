use anyhow::{bail, Context};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};

use utils::Kind;
use utils::Message;

type Tx = mpsc::Sender<Arc<Vec<u8>>>;
type ConnId = u64;

#[derive(Clone)]
struct RoomPeer {
    conn_id: ConnId,
    device_id: Option<String>,
    tx: Tx,
}

type SharedRooms = Arc<Mutex<HashMap<String, Vec<RoomPeer>>>>;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

fn should_forward(
    sender_conn_id: ConnId,
    sender_device_id: Option<&str>,
    peer_conn_id: ConnId,
    peer_device_id: Option<&str>,
) -> bool {
    if peer_conn_id == sender_conn_id {
        return false;
    }
    if let (Some(src), Some(dst)) = (sender_device_id, peer_device_id) {
        if !src.is_empty() && src == dst {
            return false;
        }
    }
    true
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .try_init();

    let mut addr = std::env::var("RELAY_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());

    // Minimal CLI parsing (avoid extra deps):
    //   relay --bind 127.0.0.1:8080
    // Env RELAY_ADDR still works and is the default when no args are given.
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--bind" | "--addr" => {
                addr = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for {a}"))?;
            }
            "-h" | "--help" => {
                println!("Usage: relay [--bind <ip:port>]\n\nEnv: RELAY_ADDR=<ip:port>");
                return Ok(());
            }
            other => bail!("unknown arg: {other}"),
        }
    }

    println!("Relay listening on {}", addr);
    let listener = TcpListener::bind(&addr).await.context("bind")?;
    let rooms: SharedRooms = Arc::new(Mutex::new(HashMap::new()));

    loop {
        let (socket, peer) = listener.accept().await.context("accept")?;
        let rooms = rooms.clone();
        log::info!("relay: accept peer={}", peer);
        tokio::spawn(async move {
            if let Err(e) = handle_conn(socket, rooms, peer).await {
                log::warn!("relay: connection error peer={} err={:?}", peer, e);
            }
        });
    }
}

async fn handle_conn(
    socket: TcpStream,
    rooms: SharedRooms,
    peer: std::net::SocketAddr,
) -> anyhow::Result<()> {
    let conn_id: ConnId = next_conn_id();
    let (mut reader, mut writer_half) = socket.into_split();
    // create outbound channel
    let (tx, mut rx) = mpsc::channel::<Arc<Vec<u8>>>(32);
    // writer task
    let writer = tokio::spawn(async move {
        while let Some(buf) = rx.recv().await {
            // write length (u32 BE) then payload
            if writer_half.write_u32(buf.len() as u32).await.is_err() {
                break;
            }
            if writer_half.write_all(buf.as_slice()).await.is_err() {
                break;
            }
        }
    });

    // read loop
    // If a peer goes away without FIN/RST (e.g. network loss), we may not notice promptly.
    // A conservative idle timeout plus client heartbeat keeps the room membership fresh.
    let idle_timeout = Duration::from_secs(120);
    let mut registered_room: Option<String> = None;
    loop {
        // read len
        let len = match tokio::time::timeout(idle_timeout, reader.read_u32()).await {
            Ok(Ok(l)) => l as usize,
            Ok(Err(_)) => break,
            Err(_) => {
                log::warn!(
                    "relay: idle timeout peer={} conn_id={} ({}s)",
                    peer,
                    conn_id,
                    idle_timeout.as_secs()
                );
                break;
            }
        };
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await.context("read payload")?;
        let msg = match Message::try_from_bytes(&buf) {
            Ok(m) => m,
            Err(e) => {
                let prefix_len = buf.len().min(16);
                log::warn!(
                    "relay: decode failed peer={} conn_id={} len={} prefix={:02x?} err={:?}",
                    peer,
                    conn_id,
                    len,
                    &buf[..prefix_len],
                    e
                );
                // Protocol mismatch / corrupt frame: drop the connection to resync.
                break;
            }
        };

        let msg_device_id = {
            let trimmed = msg.device_id.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        // register sender into room when first message arrives
        if registered_room.is_none() {
            let r = msg.room.clone();
            let mut map = rooms.lock().await;
            map.entry(r.clone()).or_default().push(RoomPeer {
                conn_id,
                device_id: msg_device_id.clone(),
                tx: tx.clone(),
            });
            registered_room = Some(r);
            log::info!(
                "relay: register peer={} conn_id={} device_id={:?} room={}",
                peer,
                conn_id,
                msg_device_id,
                registered_room.as_deref().unwrap_or("?")
            );
        } else if let Some(ref did) = msg_device_id {
            if let Some(ref room) = registered_room {
                let mut map = rooms.lock().await;
                if let Some(list) = map.get_mut(room) {
                    if let Some(entry) = list.iter_mut().find(|p| p.conn_id == conn_id) {
                        if entry.device_id.as_deref() != Some(did.as_str()) {
                            entry.device_id = Some(did.clone());
                        }
                    }
                }
            }
        }

        // broadcast to room
        if matches!(msg.kind, Kind::Join) {
            continue;
        }
        let room = msg.room.clone();
        // Forward original bytes as-is via Arc to avoid copying multi-MB payloads per peer.
        let out = Arc::new(buf);
        let mut map = rooms.lock().await;
        if let Some(list) = map.get_mut(&room) {
            // Drop only closed channels (a full channel should not kick the client).
            list.retain(|p| !p.tx.is_closed());
            let mut sent = 0usize;
            for target in list.iter() {
                if !should_forward(
                    conn_id,
                    msg_device_id.as_deref(),
                    target.conn_id,
                    target.device_id.as_deref(),
                ) {
                    continue;
                }
                if target.tx.try_send(Arc::clone(&out)).is_ok() {
                    sent += 1;
                } else {
                    log::warn!(
                        "relay: outbound channel full, dropped frame room={} target_conn={}",
                        room,
                        target.conn_id
                    );
                }
            }
            log::debug!(
                "relay: broadcast room={} from_conn={} from_device={:?} peer={} sent={} bytes={}",
                room,
                conn_id,
                msg_device_id,
                peer,
                sent,
                out.len()
            );
        }
    }

    // cleanup writer
    drop(tx);
    let _ = writer.await;
    // remove from rooms and prune empty room entries
    if let Some(room) = registered_room.clone() {
        let mut map = rooms.lock().await;
        if let Some(list) = map.get_mut(&room) {
            list.retain(|p| p.conn_id != conn_id && !p.tx.is_closed());
            if list.is_empty() {
                map.remove(&room);
            }
        }
    }

    log::info!(
        "relay: disconnect peer={} conn_id={} room={:?}",
        peer,
        conn_id,
        registered_room
    );

    Ok(())
}

fn next_conn_id() -> ConnId {
    NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::should_forward;

    #[test]
    fn skips_same_connection_and_same_device() {
        assert!(!should_forward(1, Some("dev-a"), 1, Some("dev-a")));
        assert!(!should_forward(1, Some("dev-a"), 2, Some("dev-a")));
        assert!(should_forward(1, Some("dev-a"), 2, Some("dev-b")));
        assert!(should_forward(1, Some("dev-a"), 2, None));
        assert!(should_forward(1, None, 2, Some("dev-b")));
    }
}
