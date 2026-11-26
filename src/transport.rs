//! The DEALER belongs to one thread. It must keep forwarding replies even
//! while the bounded incoming channel is full.
use super::OutboundReply;
use log::{error, info, warn};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
use tokio::sync::mpsc;

pub(crate) type Frames = Vec<Vec<u8>>;

fn connect(context: &zmq::Context, endpoint: &str) -> zmq::Result<zmq::Socket> {
    let socket = context.socket(zmq::DEALER)?;
    socket.set_linger(0)?;
    socket.set_identity(b"telegram")?;
    socket.set_immediate(true)?;
    socket.set_rcvhwm(128)?;
    socket.set_sndhwm(128)?;
    socket.set_maxmsgsize(128 * 1024)?;
    socket.set_reconnect_ivl(1000)?;
    socket.set_reconnect_ivl_max(30_000)?;
    socket.connect(endpoint)?;
    Ok(socket)
}

fn recv_frames(socket: &zmq::Socket) -> zmq::Result<Frames> {
    let mut frames = Vec::with_capacity(2);
    loop {
        let frame = socket.recv_msg(zmq::DONTWAIT)?;
        if frames.len() < 2 {
            frames.push(frame.to_vec());
        }
        if !frame.get_more() {
            return Ok(frames);
        }
    }
}

fn flush_replies(
    socket: &zmq::Socket,
    replies: &mut mpsc::Receiver<OutboundReply>,
    pending: &mut Option<OutboundReply>,
) -> zmq::Result<()> {
    for _ in 0..32 {
        let Some(reply) = pending.take().or_else(|| replies.try_recv().ok()) else {
            break;
        };
        if let Err(error) = socket.send_multipart(
            [reply.target.as_slice(), reply.payload.as_slice()],
            zmq::DONTWAIT,
        ) {
            *pending = Some(reply);
            if error == zmq::Error::EAGAIN {
                break;
            }
            return Err(error);
        }
    }
    Ok(())
}

pub(crate) fn listen(
    endpoint: &str,
    events: mpsc::Sender<Frames>,
    mut replies: mpsc::Receiver<OutboundReply>,
    shutdown: &AtomicBool,
) {
    let context = zmq::Context::new();
    let mut outbound = None;
    while !shutdown.load(Ordering::Acquire) {
        let socket = match connect(&context, endpoint) {
            Ok(socket) => socket,
            Err(error) => {
                error!("ZMQ: cannot configure listener at {endpoint}: {error}. Retrying in 5s");
                thread::park_timeout(Duration::from_secs(5));
                continue;
            }
        };
        info!("ZMQ: DEALER configured for {endpoint} with automatic reconnect");
        let mut items = [socket.as_poll_item(zmq::POLLIN)];
        loop {
            if let Err(error) = flush_replies(&socket, &mut replies, &mut outbound) {
                error!("ZMQ: acknowledgement send failed: {error}");
                break;
            }
            if replies.is_closed() && replies.is_empty() && outbound.is_none() {
                return;
            }
            if shutdown.load(Ordering::Acquire) {
                if outbound.is_some() || !replies.is_empty() {
                    warn!("ZMQ: stopping with unsent acknowledgements. Publishers can replay their delivery IDs");
                }
                return;
            }
            // Reserve before reading. A concurrent shutdown can close intake and
            // still drain a frame already taken off the socket with this permit.
            let slot = match events.try_reserve() {
                Ok(slot) => slot,
                Err(_) => {
                    thread::park_timeout(Duration::from_millis(20));
                    continue;
                }
            };
            match zmq::poll(&mut items, 100) {
                Ok(0) | Err(zmq::Error::EINTR) => continue,
                Ok(_) => match recv_frames(&socket) {
                    Ok(frames) => slot.send(frames),
                    Err(zmq::Error::EAGAIN | zmq::Error::EINTR) => continue,
                    Err(error) => {
                        error!("ZMQ: receive failed: {error}");
                        break;
                    }
                },
                Err(error) => {
                    error!("ZMQ: poll failed: {error}");
                    break;
                }
            }
        }
        thread::park_timeout(Duration::from_secs(1));
    }
}
