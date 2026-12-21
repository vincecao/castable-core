//! Optional FCast v2 receiver for direct MP4 playback.
//!
//! The host opts in by binding a listener and owns its lifetime and discovery.

use crate::{Handle, MediaDescriptor, PlaybackStatus, Sender, SenderCommand, TransportState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};

pub const PORT: u16 = 46899;
pub const SERVICE: &str = "_fcast._tcp";
const MAX_FRAME: u32 = 32_000;
const MAX_CONNECTIONS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(500);
const PING_AFTER: Duration = Duration::from_secs(3);
const SILENCE_TIMEOUT: Duration = Duration::from_secs(6);

mod opcode {
    pub const PLAY: u8 = 1;
    pub const PAUSE: u8 = 2;
    pub const RESUME: u8 = 3;
    pub const STOP: u8 = 4;
    pub const SEEK: u8 = 5;
    pub const PLAYBACK_UPDATE: u8 = 6;
    pub const SET_VOLUME: u8 = 8;
    pub const PLAYBACK_ERROR: u8 = 9;
    pub const SET_SPEED: u8 = 10;
    pub const VERSION: u8 = 11;
    pub const PING: u8 = 12;
    pub const PONG: u8 = 13;
}

/// Runs on a host-provided listener. Dropping this future closes the listener
/// and all FCast connections. Use only on a trusted LAN.
pub async fn serve(listener: TcpListener, handle: Handle) -> io::Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = accepted?;
                let sender = handle.sender();
                connections.spawn(async move {
                    if let Err(error) = session(stream, sender).await {
                        tracing::debug!(kind = ?error.kind(), "FCast connection ended");
                    }
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn session(stream: TcpStream, sender: Sender) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    send(&mut writer, opcode::VERSION, Some(json!({ "version": 2 }))).await?;
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous: Option<PlaybackStatus> = None;
    let mut last_incoming = Instant::now();
    let mut pinged = false;

    loop {
        tokio::select! {
            ready = reader.fill_buf() => {
                if ready?.is_empty() {
                    return Ok(());
                }
                let (frame_opcode, body) = timeout(IO_TIMEOUT, read_frame(&mut reader)).await??;
                last_incoming = Instant::now();
                pinged = false;
                if frame_opcode == opcode::PING && body.is_empty() {
                    send(&mut writer, opcode::PONG, None).await?;
                } else if let Err(message) = command(&sender, frame_opcode, &body).await {
                    send(&mut writer, opcode::PLAYBACK_ERROR, Some(json!({ "message": message }))).await?;
                }
            }
            _ = ticks.tick() => {
                let silence = last_incoming.elapsed();
                if silence >= SILENCE_TIMEOUT {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "FCast sender stopped answering"));
                }
                if silence >= PING_AFTER && !pinged {
                    send(&mut writer, opcode::PING, None).await?;
                    pinged = true;
                }

                let status = sender.status().await.map_err(io::Error::other)?;
                let last_error = previous.as_ref().and_then(|last| last.error.as_ref());
                if let Some(error) = status.error.as_ref().filter(|error| Some(*error) != last_error) {
                    send(&mut writer, opcode::PLAYBACK_ERROR, Some(json!({ "message": error.code.summary() }))).await?;
                }
                if previous.as_ref() != Some(&status) {
                    send(&mut writer, opcode::PLAYBACK_UPDATE, Some(update(&status))).await?;
                    previous = Some(status);
                }
            }
        }
    }
}

async fn read_frame(reader: &mut (impl AsyncReadExt + Unpin)) -> io::Result<(u8, Vec<u8>)> {
    let size = reader.read_u32_le().await?;
    if !(1..=MAX_FRAME).contains(&size) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid FCast frame size"));
    }
    let frame_opcode = reader.read_u8().await?;
    let mut body = vec![0; (size - 1) as usize];
    reader.read_exact(&mut body).await?;
    Ok((frame_opcode, body))
}

async fn send(writer: &mut (impl AsyncWriteExt + Unpin), frame_opcode: u8, body: Option<Value>) -> io::Result<()> {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    timeout(IO_TIMEOUT, async {
        writer.write_u32_le((body.len() + 1) as u32).await?;
        writer.write_u8(frame_opcode).await?;
        writer.write_all(body.as_bytes()).await
    })
    .await?
}

#[derive(Deserialize)]
struct Play {
    container: String,
    url: Option<String>,
    content: Option<String>,
    time: Option<f64>,
    speed: Option<f64>,
    headers: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct Seek {
    time: f64,
}

#[derive(Deserialize)]
struct Version {
    version: u32,
}

fn position(seconds: f64) -> Result<Duration, String> {
    Duration::try_from_secs_f64(seconds).map_err(|_| "invalid playback position".into())
}

fn direct_mp4(container: &str) -> bool {
    container.split(';').next().is_some_and(|mime| mime.trim().eq_ignore_ascii_case("video/mp4"))
}

async fn command(sender: &Sender, frame_opcode: u8, body: &[u8]) -> Result<(), String> {
    let invalid = |_| "invalid FCast message".to_owned();
    let command = match frame_opcode {
        opcode::PLAY => {
            let play: Play = serde_json::from_slice(body).map_err(invalid)?;
            if !direct_mp4(&play.container) || play.content.is_some() || play.speed.is_some_and(|rate| rate != 1.0) {
                return Err("only direct MP4 playback at normal speed is supported".into());
            }
            if play.headers.as_ref().is_some_and(|headers| !headers.is_empty()) {
                return Err("sender request headers are not supported".into());
            }
            let Some(url) = play.url.filter(|url| !url.trim().is_empty()) else {
                return Err("direct MP4 playback needs a URL".into());
            };
            let start = play.time.map(position).transpose()?.filter(|time| !time.is_zero());
            let media = MediaDescriptor::from_url_and_mime(url.trim(), Some(play.container));
            if media.format() != Some("mp4") {
                return Err("only direct MP4 playback at normal speed is supported".into());
            }
            sender.command(SenderCommand::SetUri(media)).await.map_err(|error| error.to_string())?;
            if let Some(to) = start {
                sender.command(SenderCommand::Seek { to }).await.map_err(|error| error.to_string())?;
            }
            SenderCommand::Play
        }
        opcode::PAUSE if body.is_empty() => SenderCommand::Pause,
        opcode::RESUME if body.is_empty() => SenderCommand::Play,
        opcode::STOP if body.is_empty() => SenderCommand::Stop,
        opcode::SEEK => {
            let seek: Seek = serde_json::from_slice(body).map_err(invalid)?;
            SenderCommand::Seek { to: position(seek.time)? }
        }
        opcode::SET_VOLUME | opcode::SET_SPEED => return Err("FCast volume and speed control are not supported".into()),
        opcode::VERSION => {
            let version: Version = serde_json::from_slice(body).map_err(invalid)?;
            return if version.version >= 2 { Ok(()) } else { Err("FCast version 2 is required".into()) };
        }
        opcode::PONG if body.is_empty() => return Ok(()),
        _ => return Err("unsupported FCast message".into()),
    };
    sender.command(command).await.map_err(|error| error.to_string())
}

fn update(status: &PlaybackStatus) -> Value {
    let state = match status.state {
        TransportState::Playing => 1,
        TransportState::PausedPlayback => 2,
        TransportState::NoMediaPresent | TransportState::Stopped | TransportState::Transitioning => 0,
    };
    json!({
        "generationTime": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        "time": status.position.as_secs_f64(),
        "duration": status.duration.unwrap_or_default().as_secs_f64(),
        "state": state,
        "speed": status.rate,
    })
}
