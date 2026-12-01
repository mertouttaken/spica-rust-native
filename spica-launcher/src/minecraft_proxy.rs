mod auth;
#[cfg(test)]
mod tests;
mod wire;

use crate::config::ProxyConfig;
pub use auth::SECRET_ENV;
use auth::{valid_username, Auth, Profile};
use openssl::symm::Mode;
use spica_protocol::{write_mc_string, write_varint, PROTOCOL_VERSION_1_21_4};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{
    tcp::{OwnedReadHalf, OwnedWriteHalf},
    TcpListener, TcpStream,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{timeout, Instant};
use wire::{cipher, invalid, number, string, Reader, Writer, MAX_FRAME};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
const RELAY_TIMEOUT: Duration = Duration::from_secs(120);
const PLAY_START_CONFIGURATION: u8 = 0x70;
const CONFIG_FINISH: u8 = 0x03;
const BUNDLE_DELIMITER: u8 = 0x00;
const ENTITY_EVENT: u8 = 0x1f;
const ENTITY_POSITION_SYNC: u8 = 0x20;
const MOVE_ENTITY_POS: u8 = 0x2f;
const MOVE_ENTITY_POS_ROT: u8 = 0x30;
const MOVE_ENTITY_ROT: u8 = 0x32;
const ROTATE_HEAD: u8 = 0x4d;
const SET_ENTITY_DATA: u8 = 0x5d;
const SET_ENTITY_MOTION: u8 = 0x5f;
const SOUND_AT_POSITION: u8 = 0x6f;
const TELEPORT_ENTITY: u8 = 0x77;
const MAX_MOVEMENT_SLOTS: usize = 4096;
type Input = Reader<OwnedReadHalf>;
type Output = Writer<OwnedWriteHalf>;

struct Proxy {
    config: ProxyConfig,
    auth: Arc<Auth>,
    logins: Semaphore,
    workers: Arc<Semaphore>,
}

pub async fn start(
    config: ProxyConfig,
    shutdown: watch::Receiver<bool>,
) -> io::Result<JoinHandle<()>> {
    config.validate().map_err(io::Error::other)?;
    let secret = std::env::var(SECRET_ENV)
        .map_err(|_| invalid("Set SPICA_PROXY_FORWARDING_SECRET before enabling the proxy"))?;
    let auth = tokio::task::spawn_blocking(move || Auth::new(&secret))
        .await
        .map_err(io::Error::other)??;
    let listener = TcpListener::bind(config.listen).await?;
    Ok(launch(config, listener, auth, shutdown))
}

fn launch(config: ProxyConfig, listener: TcpListener, auth: Auth, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
    let limit = Arc::new(Semaphore::new(config.max_connections));
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 16);
    let proxy = Arc::new(Proxy {
        config,
        auth: Arc::new(auth),
        logins: Semaphore::new(16),
        workers: Arc::new(Semaphore::new(workers)),
    });
    tokio::spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = sessions.join_next(), if !sessions.is_empty() => {},
                connection = listener.accept() => {
                    match connection {
                        Ok((stream, peer)) => {
                            let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                            let proxy = proxy.clone();
                            sessions.spawn(async move {
                                let _permit = permit;
                                let _ = proxy.serve(stream, peer).await;
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                    }
                }
            }
        }
        sessions.shutdown().await;
    })
}

fn split(stream: TcpStream) -> io::Result<(Input, Output)> {
    stream.set_nodelay(true)?;
    let (read, write) = stream.into_split();
    Ok((Reader::new(read), Writer::new(write)))
}

async fn required(reader: &mut Input, max: usize, workers: &Arc<Semaphore>) -> io::Result<Vec<u8>> {
    reader
        .packet(max, None, workers)
        .await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Login connection closed"))
}

impl Proxy {
    async fn serve(&self, stream: TcpStream, peer: SocketAddr) -> io::Result<()> {
        let (mut client, mut output) = split(stream)?;
        let Some((mut backend, mut upstream, login)) =
            timeout(LOGIN_TIMEOUT, self.prepare(&mut client, &mut output, peer)).await??
        else {
            return Ok(());
        };
        if !login {
            return timeout(
                LOGIN_TIMEOUT,
                self.status(&mut client, &mut output, &mut backend, &mut upstream),
            )
            .await?;
        }
        let threshold = Some(self.config.compression_threshold);
        let delay = Duration::from_millis(self.config.movement_coalesce_ms);
        tokio::select! {
            response = to_client(&mut backend, &mut output, threshold, delay, &self.workers) => response,
            request = relay_upstream(&mut client, &mut upstream, threshold, &self.workers) => request,
        }
    }

    async fn status(
        &self,
        client: &mut Input,
        output: &mut Output,
        backend: &mut Input,
        upstream: &mut Output,
    ) -> io::Result<()> {
        let request = required(client, 1, &self.workers).await?;
        if request != [0] {
            return Err(invalid("Invalid server list request"));
        }
        upstream.packet(request, None, &self.workers).await?;
        let response = required(backend, MAX_FRAME, &self.workers).await?;
        output.packet(response, None, &self.workers).await?;
        if let Some(ping) = client.packet(9, None, &self.workers).await? {
            if ping.len() != 9 || ping[0] != 1 {
                return Err(invalid("Invalid server list ping"));
            }
            upstream.packet(ping, None, &self.workers).await?;
            let pong = required(backend, 9, &self.workers).await?;
            output.packet(pong, None, &self.workers).await?;
        }
        Ok(())
    }

    async fn prepare(
        &self,
        client: &mut Input,
        output: &mut Output,
        peer: SocketAddr,
    ) -> io::Result<Option<(Input, Output, bool)>> {
        let packet = required(client, 2048, &self.workers).await?;
        let mut fields = packet.as_slice();
        if number(&mut fields)? != 0 {
            return Err(invalid("Unexpected Minecraft handshake packet"));
        }
        let protocol = number(&mut fields)?;
        let host = string(&mut fields, 1020)?;
        if host.encode_utf16().count() > 255
            || host.chars().any(char::is_control)
            || fields.len() < 2
        {
            return Err(invalid("Invalid Minecraft handshake address"));
        }
        fields = &fields[2..];
        let intent = number(&mut fields)?;
        if !fields.is_empty() || !matches!(intent, 1 | 2) {
            return Err(invalid("Unsupported Minecraft handshake intent"));
        }
        if intent == 1 {
            let (backend, mut upstream) = split(TcpStream::connect(self.config.backend()).await?)?;
            upstream.packet(packet, None, &self.workers).await?;
            return Ok(Some((backend, upstream, false)));
        }
        if protocol != PROTOCOL_VERSION_1_21_4 {
            let reason = br#"{"text":"This proxy requires Minecraft 1.21.4."}"#;
            let mut packet = vec![0];
            wire::put_bytes(&mut packet, reason);
            output.packet(packet, None, &self.workers).await?;
            return Ok(None);
        }
        let _login = self.logins.try_acquire().map_err(io::Error::other)?;
        let profile = self.authenticate(client, output).await?;
        let (mut backend, mut upstream) = split(TcpStream::connect(self.config.backend()).await?)?;
        upstream.packet(packet, None, &self.workers).await?;
        let mut hello = vec![0];
        write_mc_string(&mut hello, &profile.name);
        hello.extend_from_slice(&profile.id);
        upstream.packet(hello, None, &self.workers).await?;
        if self
            .backend_login(&mut backend, &mut upstream, client, output, peer, &profile)
            .await?
        {
            Ok(Some((backend, upstream, true)))
        } else {
            Ok(None)
        }
    }

    async fn authenticate(&self, client: &mut Input, output: &mut Output) -> io::Result<Profile> {
        let hello = required(client, 256, &self.workers).await?;
        let mut fields = hello.as_slice();
        if number(&mut fields)? != 0 {
            return Err(invalid("Expected Minecraft Login Start"));
        }
        let name = string(&mut fields, 16)?;
        if !valid_username(name) || fields.len() != 16 {
            return Err(invalid("Invalid Minecraft Login Start fields"));
        }
        let mut token = [0; 4];
        getrandom::getrandom(&mut token)
            .map_err(|_| io::Error::other("OS randomness unavailable"))?;
        output
            .packet(self.auth.challenge(&token), None, &self.workers)
            .await?;
        let answer = required(client, 1024, &self.workers).await?;
        let auth = self.auth.clone();
        let secret =
            wire::blocking(&self.workers, move || auth.open_challenge(&answer, &token)).await?;
        client.cipher = Some(cipher(&secret, Mode::Decrypt)?);
        output.cipher = Some(cipher(&secret, Mode::Encrypt)?);
        match self.auth.session(name, &secret).await {
            Ok(profile) => Ok(profile),
            Err(error) => {
                let mut packet = vec![0];
                write_mc_string(
                    &mut packet,
                    r#"{"text":"Minecraft session verification failed."}"#,
                );
                output.packet(packet, None, &self.workers).await?;
                Err(error)
            }
        }
    }

    async fn backend_login(
        &self,
        backend: &mut Input,
        upstream: &mut Output,
        client: &mut Input,
        output: &mut Output,
        peer: SocketAddr,
        profile: &Profile,
    ) -> io::Result<bool> {
        let mut forwarded = false;
        loop {
            let packet = required(backend, MAX_FRAME, &self.workers).await?;
            let mut fields = packet.as_slice();
            match number(&mut fields)? {
                0 => {
                    output.packet(packet, None, &self.workers).await?;
                    return Ok(false);
                }
                2 => {
                    if !forwarded || !fields.starts_with(&profile.id) {
                        return Err(invalid("Backend did not confirm the authenticated profile"));
                    }
                    let mut compression = vec![3];
                    write_varint(&mut compression, self.config.compression_threshold as i32);
                    output.packet(compression, None, &self.workers).await?;
                    output.packet(packet, Some(self.config.compression_threshold), &self.workers).await?;
                    let ack = client.packet(32, Some(self.config.compression_threshold), &self.workers).await?;
                    if ack.as_deref() != Some(&[3]) {
                        return Err(invalid("Expected Minecraft Login Acknowledged"));
                    }
                    upstream.packet(vec![3], None, &self.workers).await?;
                    return Ok(true);
                }
                4 => {
                    let transaction = number(&mut fields)?;
                    if string(&mut fields, 256)? == "velocity:player_info" {
                        if forwarded || !matches!(fields, [1..=4]) {
                            return Err(invalid("Invalid or repeated modern forwarding request"));
                        }
                        let answer = self.auth.forwarding(transaction, peer.ip(), profile)?;
                        upstream.packet(answer, None, &self.workers).await?;
                        forwarded = true;
                    } else {
                        output.packet(packet, None, &self.workers).await?;
                        let answer = required(client, MAX_FRAME, &self.workers).await?;
                        let mut fields = answer.as_slice();
                        if number(&mut fields)? != 2 || number(&mut fields)? != transaction {
                            return Err(invalid("Unmatched Minecraft login plugin response"));
                        }
                        upstream.packet(answer, None, &self.workers).await?;
                    }
                }
                5 => {
                    let key = string(&mut fields, 32767)?.to_owned();
                    if !fields.is_empty() {
                        return Err(invalid("Invalid Minecraft login cookie request"));
                    }
                    output.packet(packet, None, &self.workers).await?;
                    let answer = required(client, MAX_FRAME, &self.workers).await?;
                    let mut fields = answer.as_slice();
                    if number(&mut fields)? != 4 || string(&mut fields, 32767)? != key {
                        return Err(invalid("Unmatched Minecraft login cookie response"));
                    }
                    upstream.packet(answer, None, &self.workers).await?;
                }
                1 | 3 => return Err(invalid("Purpur backend must use modern forwarding and disable transport encryption and compression")),
                _ => return Err(invalid("Unsupported Purpur login packet")),
            }
        }
    }
}

async fn relay_upstream(
    client: &mut Input,
    backend: &mut Output,
    threshold: Option<usize>,
    workers: &Arc<Semaphore>,
) -> io::Result<()> {
    while let Some(packet) =
        timeout(RELAY_TIMEOUT, client.packet(MAX_FRAME, threshold, workers)).await??
    {
        timeout(RELAY_TIMEOUT, backend.packet(packet, None, workers)).await??;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Movement {
    kind: u8,
    entity: i32,
    ground: Option<u8>,
    offset: usize,
}

impl Movement {
    fn key(self) -> (i32, bool) {
        (self.entity, self.kind == ROTATE_HEAD)
    }
}

fn movement(packet: &[u8]) -> Option<Movement> {
    let (&kind, mut body) = packet.split_first()?;
    if !matches!(kind, MOVE_ENTITY_POS | MOVE_ENTITY_POS_ROT | MOVE_ENTITY_ROT | ROTATE_HEAD) {
        return None;
    }
    let entity = number(&mut body).ok()?;
    let ground = match (kind, body) {
        (ROTATE_HEAD, [_]) => None,
        (MOVE_ENTITY_ROT, [_, _, ground @ 0..=1])
        | (MOVE_ENTITY_POS, [_, _, _, _, _, _, ground @ 0..=1])
        | (MOVE_ENTITY_POS_ROT, [_, _, _, _, _, _, _, _, ground @ 0..=1]) => Some(*ground),
        _ => return None,
    };
    Some(Movement { kind, entity, ground, offset: packet.len() - body.len() })
}

fn merge_movement(old: &[u8], a: Movement, new: &mut [u8], b: Movement) -> bool {
    if a.entity != b.entity || a.kind != b.kind || a.ground != b.ground {
        return false;
    }
    if !matches!(a.kind, MOVE_ENTITY_POS | MOVE_ENTITY_POS_ROT) {
        return true;
    }
    let (previous, current) = (a.offset, b.offset);
    let mut combined = [0; 6];
    for offset in [0, 2, 4] {
        let first = i16::from_be_bytes([old[previous + offset], old[previous + offset + 1]]);
        let next = i16::from_be_bytes([new[current + offset], new[current + offset + 1]]);
        let Some(sum) = first.checked_add(next) else {
            return false;
        };
        // A zero delta keeps the original floating-point axis. Do not erase a quantizing move.
        if sum == 0 && first != 0 {
            return false;
        }
        combined[offset..offset + 2].copy_from_slice(&sum.to_be_bytes());
    }
    new[current..current + 6].copy_from_slice(&combined);
    true
}

fn entity_barrier(packet: &[u8]) -> Option<i32> {
    let (&kind, mut body) = packet.split_first()?;
    match kind {
        ENTITY_EVENT if body.len() == 5 => Some(i32::from_be_bytes(body[..4].try_into().ok()?)),
        ENTITY_POSITION_SYNC | TELEPORT_ENTITY | SET_ENTITY_DATA | SET_ENTITY_MOTION => {
            number(&mut body).ok()
        }
        _ => None,
    }
}

#[derive(Default)]
struct MovementWindow {
    deadline: Option<Instant>,
    slots: Vec<Option<(Movement, Vec<u8>)>>,
    indices: HashMap<(i32, bool), usize>,
    #[cfg(test)]
    merged: u64,
}

impl MovementWindow {
    fn push(&mut self, movement: Movement, mut packet: Vec<u8>, delay: Duration) -> Option<Vec<u8>> {
        if let Some(&index) = self.indices.get(&movement.key()) {
            let (old_movement, old) = self.slots[index].take().expect("indexed movement slot");
            let merged = merge_movement(&old, old_movement, &mut packet, movement);
            self.slots[index] = Some((movement, packet));
            if merged {
                #[cfg(test)]
                {
                    self.merged += 1;
                }
                return None;
            }
            return Some(old);
        }
        self.deadline.get_or_insert_with(|| Instant::now() + delay);
        self.indices.insert(movement.key(), self.slots.len());
        self.slots.push(Some((movement, packet)));
        None
    }

    fn take_entity(&mut self, entity: i32, include_head: bool) -> [Option<Vec<u8>>; 2] {
        let body = self.indices.remove(&(entity, false));
        let head = include_head.then(|| self.indices.remove(&(entity, true))).flatten();
        let mut indices = [body, head];
        indices.sort_unstable();
        let packets = indices.map(|i| i.and_then(|i| self.slots[i].take().map(|(_, packet)| packet)));
        if self.indices.is_empty() {
            drop(self.drain());
        }
        packets
    }

    fn drain(&mut self) -> impl Iterator<Item = Vec<u8>> + '_ {
        self.deadline = None;
        self.indices.clear();
        #[cfg(test)]
        if self.merged != 0 {
            tests::MERGED.fetch_add(std::mem::take(&mut self.merged), std::sync::atomic::Ordering::Relaxed);
        }
        self.slots.drain(..).flatten().map(|(_, packet)| packet)
    }
}

async fn queue_movement<W: AsyncWrite + Unpin>(
    window: &mut MovementWindow,
    client: &mut Writer<W>,
    threshold: Option<usize>,
    workers: &Arc<Semaphore>,
) -> io::Result<()> {
    for packet in window.drain() {
        client.queue(packet, threshold, workers).await?;
    }
    Ok(())
}

async fn to_client<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    backend: &mut Reader<R>,
    client: &mut Writer<W>,
    threshold: Option<usize>,
    delay: Duration,
    workers: &Arc<Semaphore>,
) -> io::Result<()> {
    let mut window = MovementWindow::default();
    let mut bundled = false;
    let mut play = false;
    let deadline_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(deadline_timer);
    #[cfg(test)]
    let mut trace = tests::PlayTrace::default();
    loop {
        if !backend.complete_plain_frame_buffered() {
            timeout(RELAY_TIMEOUT, client.flush()).await??;
        }
        let next = timeout(RELAY_TIMEOUT, backend.packet(MAX_FRAME, None, workers));
        tokio::pin!(next);
        let packet = if let Some(deadline) = window.deadline {
            if deadline_timer.deadline() != deadline {
                deadline_timer.as_mut().reset(deadline);
            }
            tokio::select! {
                biased;
                _ = &mut deadline_timer => {
                    timeout(RELAY_TIMEOUT, async {
                        queue_movement(&mut window, client, threshold, workers).await?;
                        client.flush().await
                    }).await??;
                    // The pending read may have consumed part of the next frame.
                    next.await??
                }
                result = &mut next => result??,
            }
        } else {
            next.await??
        };
        if let Some(packet) = packet {
            #[cfg(test)]
            if play {
                trace.record(&packet, bundled);
            }
            timeout(RELAY_TIMEOUT, async {
                if play && !delay.is_zero() && !bundled {
                    if let Some(movement) = movement(&packet) {
                        if window.slots.len() == MAX_MOVEMENT_SLOTS {
                            queue_movement(&mut window, client, threshold, workers).await?;
                        }
                        if let Some(older) = window.push(movement, packet, delay) {
                            client.queue(older, threshold, workers).await?;
                        }
                        return Ok(());
                    }
                    if let Some(entity) = entity_barrier(&packet) {
                        // Velocity affects body movement and does not read or set head yaw.
                        let include_head = packet[0] != SET_ENTITY_MOTION;
                        for older in window.take_entity(entity, include_head).into_iter().flatten() {
                            client.queue(older, threshold, workers).await?;
                        }
                    } else if packet[0] != SOUND_AT_POSITION {
                        // Preserve ordering at bundles, lifecycle/world changes and unknown packets.
                        queue_movement(&mut window, client, threshold, workers).await?;
                    }
                }
                if play && packet == [BUNDLE_DELIMITER] {
                    bundled = !bundled;
                } else if play && packet == [PLAY_START_CONFIGURATION] {
                    play = false;
                    bundled = false;
                } else if !play && packet == [CONFIG_FINISH] {
                    play = true;
                }
                client.queue(packet, threshold, workers).await
            }).await??;
        } else {
            return timeout(RELAY_TIMEOUT, async {
                queue_movement(&mut window, client, threshold, workers).await?;
                client.flush().await
            }).await?;
        }
    }
}
