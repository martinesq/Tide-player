//! Tide Connect: a phone on the LAN controls the player once approved here. A port of
//! Tide's `electron/connect/orchardConnectServer.js`, speaking the part of Socket.IO
//! (Engine.IO 4: WebSocket and long polling) its page and app use.
//!
//! Nothing listens until [`Hub::start`]. A phone gets in with a pairing token from the
//! QR code and an approval on this computer; after that with its device token, stored
//! here only as a hash. Plain HTTP, as the original: whoever can read the LAN's traffic
//! can read those tokens.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crossbeam_channel::{Receiver, Sender, bounded};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use crate::model::Track;

/// A new connection's id, its session id and the receiver of its packets.
type Opened = (u64, String, Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>);

pub const PORT: u16 = 32145;
const PROTOCOL: i64 = 3;
const PAIRING_TTL: Duration = Duration::from_secs(10 * 60);
/// A phone's message (the original takes 1 MB; nothing it sends comes near this).
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_HEAD: usize = 8 * 1024;
/// Phones connected at once, and from one address.
const MAX_CLIENTS: usize = 32;
const MAX_CLIENTS_PER_IP: usize = 8;
/// TCP connections open at once, and from one address (long polling holds two).
const MAX_SOCKETS: usize = 96;
const MAX_SOCKETS_PER_IP: usize = 24;
/// Packets waiting for one phone: one that doesn't read them is dropped.
const QUEUE: usize = 64;
const PING_EVERY: Duration = Duration::from_secs(25);
const PING_TIMEOUT: Duration = Duration::from_secs(20);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SEARCHES: usize = 4;

const PAGE: &str = include_str!("connect/page.html");
const STYLE: &str = include_str!("connect/style.css");
const CLIENT: &str = include_str!("connect/client.js");
const SOCKET_IO: &str = include_str!("connect/socket.io.js");

/// What the app has to act on. Commands and searches only come from approved phones.
#[derive(Debug)]
pub enum Event {
    /// A phone asks to be approved (its name).
    PairingRequest(String),
    /// `{type, value}`, as the page sends it.
    Command(Value),
    Search { device: String, query: String, request_id: Value },
    Library { device: String, request_id: Value },
}

/// The device file, in the original's format.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    token_hash: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    paired_at: u64,
    #[serde(default)]
    last_seen_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Store {
    version: u32,
    devices: Vec<Device>,
}

struct Pending {
    id: String,
    token: String,
    name: String,
    ip: IpAddr,
    proposed: String,
    protocol: i64,
    client: u64,
}

struct Client {
    ip: IpAddr,
    sid: String,
    polling: bool,
    tx: mpsc::Sender<String>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>,
    /// Sent Socket.IO's connect.
    joined: bool,
    /// The approved device this connection proved to be.
    device: Option<String>,
    seen: Instant,
}

#[derive(Default)]
struct State {
    clients: HashMap<u64, Client>,
    next_client: u64,
    /// Token and when it was made.
    pairings: Vec<(String, Instant)>,
    pending: Vec<Pending>,
    devices: Vec<Device>,
    /// What's playing, as last published.
    snapshot: Value,
    /// Songs sent to phones, so one asked for plays as it was listed.
    known: HashMap<String, Track>,
    address: Option<SocketAddr>,
    stop: Option<(oneshot::Sender<()>, std::thread::JoinHandle<()>)>,
    searches: usize,
}

pub struct PairingInfo {
    pub server_url: String,
    pub app_url: String,
    pub web_url: String,
    /// The web link on this computer's other addresses.
    pub alt_urls: Vec<String>,
}

pub struct PendingPhone {
    pub id: String,
    pub name: String,
    pub ip: IpAddr,
}

pub struct PairedPhone {
    pub id: String,
    pub name: String,
    pub connected: bool,
}

pub struct Hub {
    state: Mutex<State>,
    store: PathBuf,
    events: Sender<Event>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Hub {
    pub fn new(store: PathBuf, wake: impl Fn() + Send + Sync + 'static) -> (Arc<Self>, Receiver<Event>) {
        let (events, rx) = bounded(256);
        let state = State { devices: load(&store), snapshot: json!({ "status": "idle" }), ..Default::default() };
        (Arc::new(Self { state: Mutex::new(state), store, events, wake: Box::new(wake) }), rx)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Listen on `ip`, on `port` or (when it's taken) any free one.
    pub fn start(self: &Arc<Self>, ip: Ipv4Addr, port: u16) -> std::io::Result<SocketAddr> {
        let mut s = self.state();
        if let Some(address) = s.address {
            return Ok(address);
        }
        let listener = StdListener::bind((ip, port)).or_else(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied => StdListener::bind((ip, 0)),
            _ => Err(e),
        })?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (stop, stopped) = oneshot::channel();
        let hub = self.clone();
        let thread = std::thread::Builder::new().name("connect".into()).spawn(move || {
            // Dropping the runtime, on the way out, closes every connection.
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => {}
                    _ = accept(hub, listener) => {}
                }
            });
        })?;
        s.address = Some(address);
        s.stop = Some((stop, thread));
        log::info!("connect: listening on {address}");
        Ok(address)
    }

    pub fn stop(&self) {
        let running = self.state().stop.take();
        // Waited for, unlocked: the port is free again when this returns.
        if let Some((stop, thread)) = running {
            let _ = stop.send(());
            let _ = thread.join();
        }
        let mut s = self.state();
        s.address = None;
        s.clients.clear();
        s.pairings.clear();
        s.pending.clear();
        s.known.clear();
        s.searches = 0;
    }

    pub fn running(&self) -> bool {
        self.state().address.is_some()
    }

    // ------------------------------------------------------------ this computer's side
    // Only the app calls these: nothing a phone sends reaches them.

    /// The links for the pairing token in force, making one when there's none. `None`
    /// while not listening.
    pub fn pairing(&self) -> Option<PairingInfo> {
        let mut s = self.state();
        let address = s.address?;
        s.pairings.retain(|(_, made)| made.elapsed() < PAIRING_TTL);
        let token = match s.pairings.last() {
            Some((token, _)) => token.clone(),
            None => {
                let token = random_token(18);
                s.pairings.push((token.clone(), Instant::now()));
                token
            }
        };
        drop(s);
        let mut ips = if address.ip().is_unspecified() { lan_addresses(interfaces()) } else { Vec::new() }.into_iter().map(IpAddr::V4);
        let first = ips.next().unwrap_or(if address.ip().is_unspecified() { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { address.ip() });
        let url = |ip: IpAddr| format!("http://{ip}:{}", address.port());
        let server_url = url(first);
        let encoded: String = url::form_urlencoded::byte_serialize(server_url.as_bytes()).collect();
        Some(PairingInfo {
            app_url: format!("orchard-connect://pair?server={encoded}&token={token}"),
            web_url: format!("{server_url}/connect?token={token}"),
            alt_urls: ips.map(|ip| format!("{}/connect?token={token}", url(ip))).collect(),
            server_url,
        })
    }

    /// "New QR": the links handed out before stop working, and their requests go.
    pub fn refresh_pairing(&self) {
        let waiting: Vec<String> = {
            let mut s = self.state();
            s.pairings.clear();
            s.pending.iter().map(|p| p.id.clone()).collect()
        };
        for id in waiting {
            self.reject(&id);
        }
    }

    pub fn pending(&self) -> Vec<PendingPhone> {
        self.state().pending.iter().map(|p| PendingPhone { id: p.id.clone(), name: p.name.clone(), ip: p.ip }).collect()
    }

    pub fn devices(&self) -> Vec<PairedPhone> {
        let s = self.state();
        s.devices
            .iter()
            .map(|d| PairedPhone { id: d.id.clone(), name: d.name.clone(), connected: s.clients.values().any(|c| c.device.as_deref() == Some(&d.id)) })
            .collect()
    }

    /// Whether an approved phone is connected, and so wants the player's state.
    pub fn has_phones(&self) -> bool {
        self.state().clients.values().any(|c| c.device.is_some())
    }

    pub fn approve(&self, pairing_id: &str) -> bool {
        let mut s = self.state();
        let Some(i) = s.pending.iter().position(|p| p.id == pairing_id) else { return false };
        let request = s.pending.remove(i);
        if !s.clients.contains_key(&request.client) {
            return false;
        }
        // The phone's own token, unless it's too short to be one nobody can guess.
        let token = if request.proposed.len() >= 16 { request.proposed } else { random_token(24) };
        let now = crate::unix_ms();
        let device = Device { id: uuid::Uuid::new_v4().to_string(), token_hash: hash(&token), name: request.name, paired_at: now, last_seen_at: now };
        s.pairings.retain(|(t, _)| *t != request.token);
        if let Some(c) = s.clients.get_mut(&request.client) {
            c.device = Some(device.id.clone());
        }
        s.devices.push(device);
        let approved = event("connect:approved", &json!({ "deviceToken": token, "protocolVersion": request.protocol, "state": s.snapshot }));
        send(&mut s, request.client, approved);
        self.save(&s);
        true
    }

    pub fn reject(&self, pairing_id: &str) -> bool {
        let mut s = self.state();
        let Some(i) = s.pending.iter().position(|p| p.id == pairing_id) else { return false };
        let request = s.pending.remove(i);
        s.pairings.retain(|(t, _)| *t != request.token);
        send(&mut s, request.client, event("connect:rejected", &Value::Null));
        disconnect(&mut s, request.client);
        true
    }

    pub fn revoke(&self, device_id: &str) -> bool {
        let mut s = self.state();
        let before = s.devices.len();
        s.devices.retain(|d| d.id != device_id);
        if s.devices.len() == before {
            return false;
        }
        let theirs: Vec<u64> = s.clients.iter().filter(|(_, c)| c.device.as_deref() == Some(device_id)).map(|(id, _)| *id).collect();
        for client in theirs {
            send(&mut s, client, event("connect:revoked", &Value::Null));
            disconnect(&mut s, client);
        }
        self.save(&s);
        true
    }

    /// The player's state, sent to approved phones when it changed.
    pub fn publish(&self, snapshot: Value) {
        let mut s = self.state();
        if s.snapshot == snapshot {
            return;
        }
        let packet = event("connect:state", &snapshot);
        s.snapshot = snapshot;
        let paired: Vec<u64> = s.clients.iter().filter(|(_, c)| c.device.is_some()).map(|(id, _)| *id).collect();
        for client in paired {
            send(&mut s, client, packet.clone());
        }
    }

    /// A song sent to a phone before.
    pub fn known(&self, id: &str) -> Option<Track> {
        self.state().known.get(id).cloned()
    }

    pub fn search_results(&self, device: &str, request_id: Value, tracks: Vec<Track>) {
        let items: Vec<Value> = tracks.iter().take(20).map(item).collect();
        let mut s = self.state();
        s.searches = s.searches.saturating_sub(1);
        if s.known.len() > 500 {
            s.known.clear();
        }
        s.known.extend(tracks.into_iter().take(20).map(|t| (t.id.clone(), t)));
        to_device(&mut s, device, &event("connect:search-results", &json!({ "requestId": request_id, "results": items })));
    }

    pub fn library_results(&self, device: &str, request_id: Value, items: Vec<Value>) {
        to_device(&mut self.state(), device, &event("connect:library-results", &json!({ "requestId": request_id, "results": items })));
    }

    fn save(&self, s: &State) {
        let tmp = self.store.with_extension("tmp");
        let done = serde_json::to_vec_pretty(&Store { version: 1, devices: s.devices.clone() })
            .map_err(std::io::Error::from)
            .and_then(|bytes| {
                std::fs::create_dir_all(self.store.parent().unwrap_or(std::path::Path::new(".")))?;
                std::fs::write(&tmp, bytes)
            })
            .and_then(|()| std::fs::rename(&tmp, &self.store));
        if let Err(e) = done {
            log::warn!("connect: couldn't save the devices: {e}");
        }
    }

    // ------------------------------------------------------------------- phones' side

    /// A new connection's id, its session id and its packets to send, or `None` when
    /// there are too many.
    fn open(&self, ip: IpAddr, polling: bool) -> Option<Opened> {
        let mut s = self.state();
        // Stopped meanwhile.
        s.address?;
        if s.clients.values().filter(|c| c.ip == ip).count() >= MAX_CLIENTS_PER_IP {
            return None;
        }
        // Full: the oldest connection that is nobody yet makes room, so strangers holding
        // connections don't keep an approved phone out.
        if s.clients.len() >= MAX_CLIENTS {
            let idle = s.clients.iter().filter(|(id, c)| c.device.is_none() && !s.pending.iter().any(|p| p.client == **id)).map(|(id, _)| *id).min()?;
            disconnect(&mut s, idle);
        }
        s.next_client += 1;
        let id = s.next_client;
        let sid = random_token(15);
        let (tx, rx) = mpsc::channel(QUEUE);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        s.clients.insert(id, Client { ip, sid: sid.clone(), polling, tx, rx: rx.clone(), joined: false, device: None, seen: Instant::now() });
        Some((id, sid, rx))
    }

    fn close(&self, client: u64) {
        let mut s = self.state();
        let Some(c) = s.clients.remove(&client) else { return };
        let waiting = s.pending.len();
        s.pending.retain(|p| p.client != client);
        // Only a change the app shows wakes it: strangers coming and going don't.
        let mut changed = s.pending.len() != waiting;
        if let Some(d) = s.devices.iter_mut().find(|d| Some(&d.id) == c.device.as_ref()) {
            d.last_seen_at = crate::unix_ms();
            self.save(&s);
            changed = true;
        }
        drop(s);
        if changed {
            (self.wake)();
        }
    }

    /// One Engine.IO packet from `client`.
    fn packet(&self, client: u64, text: &str) {
        let mut s = self.state();
        let Some(c) = s.clients.get_mut(&client) else { return };
        c.seen = Instant::now();
        let (joined, sid) = (c.joined, c.sid.clone());
        match text.as_bytes() {
            [b'1', ..] | [b'4', b'1', ..] => {
                drop(s);
                self.close(client);
            }
            // Only the main namespace.
            [b'4', b'0', rest @ ..] if rest.first() != Some(&b'/') => {
                c.joined = true;
                send(&mut s, client, format!("40{}", json!({ "sid": sid })));
            }
            [b'4', b'2', ..] if joined => {
                let body = &text[2..];
                let digits = body.len() - body.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let (ack, body) = body.split_at(digits);
                let Ok(Value::Array(args)) = serde_json::from_str(body) else { return };
                let Some(name) = args.first().and_then(Value::as_str) else { return };
                let payload = args.get(1).cloned().unwrap_or(Value::Null);
                if name == "connect:hello" {
                    let reply = self.hello(&mut s, client, &payload);
                    if !ack.is_empty() {
                        send(&mut s, client, format!("43{ack}{}", json!([{ "ok": true, "data": reply }])));
                    }
                } else {
                    self.request(&mut s, client, name, payload);
                }
                // Not for a stranger's messages that lead nowhere.
                let changed = !self.events.is_empty() || s.clients.get(&client).is_some_and(|c| c.device.is_some());
                drop(s);
                if changed {
                    (self.wake)();
                }
            }
            _ => {}
        }
    }

    fn hello(&self, s: &mut State, client: u64, payload: &Value) -> Value {
        let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or_default();
        let protocol = payload.get("protocolVersion").and_then(Value::as_i64).unwrap_or(1).clamp(1, PROTOCOL);
        let device_token = text("deviceToken");
        let Some(ip) = s.clients.get(&client).map(|c| c.ip) else { return Value::Null };

        if !device_token.is_empty() {
            let token_hash = hash(device_token);
            if let Some(d) = s.devices.iter_mut().find(|d| d.token_hash == token_hash) {
                d.last_seen_at = crate::unix_ms();
                let id = d.id.clone();
                let before = s.clients.get_mut(&client).and_then(|c| c.device.replace(id.clone()));
                // Once a connection: a phone repeating itself doesn't rewrite the file.
                if before.as_ref() != Some(&id) {
                    self.save(s);
                }
                return json!({ "status": "approved", "protocolVersion": protocol, "state": s.snapshot });
            }
        }

        let token = text("token");
        let expired = json!({ "status": "expired", "protocolVersion": protocol });
        if !s.pairings.iter().any(|(t, made)| t == token && made.elapsed() < PAIRING_TTL) {
            return expired;
        }
        let name = device_name(text("name"));
        let proposed: String = device_token.chars().take(128).collect();
        let pending = json!({ "status": "pending", "protocolVersion": protocol });
        if let Some(request) = s.pending.iter_mut().find(|p| p.token == token) {
            // The page handing over to the app, on the same phone. From another address
            // it would be someone taking the request over just before it's approved.
            if request.ip != ip {
                return expired;
            }
            let previous = request.client;
            request.client = client;
            request.name = name.clone();
            request.protocol = protocol;
            if !proposed.is_empty() {
                request.proposed = proposed;
            }
            if previous != client {
                disconnect(s, previous);
            }
        } else {
            s.pending.push(Pending { id: uuid::Uuid::new_v4().to_string(), token: token.to_owned(), name: name.clone(), ip, proposed, protocol, client });
        }
        let _ = self.events.try_send(Event::PairingRequest(name));
        pending
    }

    /// Everything but `connect:hello`: only from a connection that proved to be a
    /// device still approved.
    fn request(&self, s: &mut State, client: u64, name: &str, payload: Value) {
        let Some(device) = s.clients.get(&client).and_then(|c| c.device.clone()) else { return };
        if !s.devices.iter().any(|d| d.id == device) {
            return;
        }
        let request_id = match payload.get("requestId") {
            Some(Value::String(id)) => Value::String(id.chars().take(64).collect()),
            Some(id @ Value::Number(_)) => id.clone(),
            _ => Value::String(String::new()),
        };
        match name {
            "connect:command" if payload.get("type").is_some_and(Value::is_string) => {
                let _ = self.events.try_send(Event::Command(payload));
            }
            "connect:search" => {
                let query: String = payload.get("query").and_then(Value::as_str).unwrap_or_default().trim().chars().take(200).collect();
                if !query.is_empty() && s.searches < MAX_SEARCHES && self.events.try_send(Event::Search { device, query, request_id }).is_ok() {
                    s.searches += 1;
                }
            }
            "connect:library" => {
                let _ = self.events.try_send(Event::Library { device, request_id });
            }
            // This port has no audio analysis to share.
            "connect:analysis" => send(s, client, event("connect:analysis-results", &json!({ "requestId": request_id, "results": [] }))),
            _ => {}
        }
    }
}

/// A song as phones get it.
fn item(t: &Track) -> Value {
    let artist = t.artist_line();
    let album = t.album.as_ref().map(|a| a.name.as_str()).unwrap_or_default();
    let thumbnail = crate::backend::art_url(t).unwrap_or_default();
    let artists: Vec<&str> = t.artists.iter().map(|a| a.name.as_str()).collect();
    json!({
        "id": t.id, "title": t.title, "artist": artist, "album": album, "thumbnail": thumbnail,
        "playbackItem": { "id": t.id, "title": t.title, "artist": artist, "artists": artists, "album": album, "thumbnail": thumbnail, "type": "song" },
    })
}

fn event(name: &str, data: &Value) -> String {
    match data {
        Value::Null => format!("42{}", json!([name])),
        data => format!("42{}", json!([name, data])),
    }
}

fn send(s: &mut State, client: u64, packet: String) {
    if let Some(c) = s.clients.get(&client)
        && c.tx.try_send(packet).is_err()
    {
        s.clients.remove(&client);
        s.pending.retain(|p| p.client != client);
    }
}

fn to_device(s: &mut State, device: &str, packet: &str) {
    let theirs: Vec<u64> = s.clients.iter().filter(|(_, c)| c.device.as_deref() == Some(device)).map(|(id, _)| *id).collect();
    for client in theirs {
        send(s, client, packet.to_owned());
    }
}

/// End a connection from this side: what's queued still goes, then its transport closes.
fn disconnect(s: &mut State, client: u64) {
    send(s, client, "41".to_owned());
    s.clients.remove(&client);
    s.pending.retain(|p| p.client != client);
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0; bytes];
    getrandom::fill(&mut buf).expect("the system's random numbers");
    URL_SAFE_NO_PAD.encode(buf)
}

/// A phone's name as shown here: short, with nothing that reorders or breaks the line.
fn device_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(60).collect();
    if clean.trim().is_empty() { "Phone".to_owned() } else { clean }
}

fn load(path: &std::path::Path) -> Vec<Device> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    match serde_json::from_str::<Store>(&text) {
        Ok(store) => store.devices.into_iter().filter(|d| !d.id.is_empty() && !d.token_hash.is_empty()).collect(),
        Err(e) => {
            // Set aside, so the next save doesn't write over what couldn't be read.
            log::warn!("connect: {}: {e}", path.display());
            let _ = std::fs::rename(path, path.with_extension("bad"));
            Vec::new()
        }
    }
}

fn interfaces() -> Vec<(String, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) => Some((i.name, ip)),
            IpAddr::V6(_) => None,
        })
        .collect()
}

/// This computer's addresses a phone could reach, the likeliest first: real adapters
/// before virtual ones (Hyper-V, WSL, VPNs), then 192.168, 10 and 172.16.
fn lan_addresses(interfaces: Vec<(String, Ipv4Addr)>) -> Vec<Ipv4Addr> {
    const VIRTUAL: [&str; 22] = [
        "vethernet", "hyperv", "hyper-v", "vmware", "vmnet", "virtualbox", "vboxnet", "wsl", "docker", "tailscale", "zerotier",
        "npcap", "loopback", "bluetooth", "tap-", "utun", "ppp", "radmin", "hamachi", "nordlynx", "wireguard", "proton",
    ];
    let is_virtual = |name: &str| {
        let name = name.to_lowercase();
        VIRTUAL.iter().any(|v| name.contains(v)) || name.split("tun").skip(1).any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let score = |ip: Ipv4Addr| match ip.octets() {
        [192, 168, ..] => 3,
        [10, ..] => 2,
        [172, 16..=31, ..] => 1,
        _ => 0,
    };
    let mut found: Vec<(bool, std::cmp::Reverse<u8>, String, Ipv4Addr)> = interfaces
        .into_iter()
        .filter(|(_, ip)| !ip.is_loopback() && !ip.is_link_local())
        .map(|(name, ip)| (is_virtual(&name), std::cmp::Reverse(score(ip)), ip.to_string(), ip))
        .collect();
    found.sort();
    found.into_iter().map(|f| f.3).collect()
}

// ------------------------------------------------------------------------- transport

type Sockets = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// One open TCP connection's place in the count.
struct Slot(Sockets, IpAddr);

impl Slot {
    fn take(sockets: &Sockets, ip: IpAddr) -> Option<Self> {
        let mut open = sockets.lock().unwrap_or_else(|e| e.into_inner());
        if open.values().sum::<usize>() >= MAX_SOCKETS || open.get(&ip).is_some_and(|n| *n >= MAX_SOCKETS_PER_IP) {
            return None;
        }
        *open.entry(ip).or_default() += 1;
        Some(Self(sockets.clone(), ip))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = open.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.1);
            }
        }
    }
}

async fn accept(hub: Arc<Hub>, listener: StdListener) {
    let listener = match TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => return log::warn!("connect: {e}"),
    };
    let sockets = Sockets::default();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(a) => a,
            Err(e) => {
                log::debug!("connect: accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(slot) = Slot::take(&sockets, peer.ip()) else { continue };
        let hub = hub.clone();
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = serve(hub, stream, peer.ip()).await {
                log::debug!("connect: {peer}: {e}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    length: usize,
    websocket_key: Option<String>,
    /// What came after the head.
    rest: Vec<u8>,
}

fn invalid(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what)
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0; 1024];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(invalid("closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 48];
        let mut parsed = httparse::Request::new(&mut headers);
        if let httparse::Status::Complete(head) = parsed.parse(&buf).map_err(|_| invalid("not HTTP"))? {
            let header = |name: &str| parsed.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name)).and_then(|h| std::str::from_utf8(h.value).ok()).map(str::trim);
            let target = parsed.path.unwrap_or_default();
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let length = match header("content-length") {
                Some(v) => v.parse().map_err(|_| invalid("bad length"))?,
                None => 0,
            };
            let upgrade = header("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
            return Ok(Request {
                method: parsed.method.unwrap_or_default().to_owned(),
                path: path.to_owned(),
                query: query.to_owned(),
                length,
                websocket_key: header("sec-websocket-key").filter(|_| upgrade).map(str::to_owned),
                rest: buf.split_off(head),
            });
        }
        if buf.len() > MAX_HEAD {
            return Err(invalid("head too long"));
        }
    }
}

async fn respond(stream: &mut TcpStream, status: &str, kind: &str, cors: bool, body: &str) -> std::io::Result<()> {
    let cors = if cors { "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST\r\nAccess-Control-Allow-Headers: Content-Type\r\n" } else { "" };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n{cors}Connection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.shutdown().await
    })
    .await?
}

async fn serve(hub: Arc<Hub>, mut stream: TcpStream, ip: IpAddr) -> std::io::Result<()> {
    let request = tokio::time::timeout(IO_TIMEOUT, read_request(&mut stream)).await??;
    if request.path.starts_with("/socket.io/") && request.path != "/socket.io/socket.io.js" {
        return socket_io(hub, stream, ip, request).await;
    }
    let (kind, body) = match request.path.as_str() {
        _ if request.method != "GET" => return respond(&mut stream, "404 Not Found", "text/plain", false, "Not found").await,
        "/" | "/connect" => ("text/html", PAGE.to_owned()),
        "/connect/client.js" => ("text/javascript", CLIENT.to_owned()),
        "/connect/style.css" => ("text/css", STYLE.to_owned()),
        "/socket.io/socket.io.js" => ("text/javascript", SOCKET_IO.to_owned()),
        "/connect-info" => {
            let Some(address) = hub.state().address else { return Ok(()) };
            let host = stream.local_addr()?.ip();
            let info = json!({
                "name": "Tide Connect", "serverUrl": format!("http://{host}:{}", address.port()), "port": address.port(),
                "preferredPort": PORT, "stable": address.port() == PORT, "protocolVersion": PROTOCOL,
            });
            return respond(&mut stream, "200 OK", "application/json", true, &info.to_string()).await;
        }
        _ => return respond(&mut stream, "404 Not Found", "text/plain", false, "Not found").await,
    };
    respond(&mut stream, "200 OK", kind, false, &body).await
}

/// Engine.IO's opening packet. No upgrades: a client that starts polling stays on it.
fn open_packet(sid: &str) -> String {
    format!(
        "0{}",
        json!({ "sid": sid, "upgrades": [], "pingInterval": PING_EVERY.as_millis() as u64, "pingTimeout": PING_TIMEOUT.as_millis() as u64, "maxPayload": MAX_MESSAGE })
    )
}

/// Pings `client` while it's there, and drops one that stopped answering or never
/// connected.
fn heartbeat(hub: Arc<Hub>, client: u64) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(PING_EVERY).await;
            let mut s = hub.state();
            let Some(c) = s.clients.get(&client) else { return };
            if !c.joined || c.seen.elapsed() > PING_EVERY + PING_TIMEOUT {
                drop(s);
                return hub.close(client);
            }
            send(&mut s, client, "2".to_owned());
        }
    });
}

async fn socket_io(hub: Arc<Hub>, mut stream: TcpStream, ip: IpAddr, request: Request) -> std::io::Result<()> {
    let params: HashMap<_, _> = url::form_urlencoded::parse(request.query.as_bytes()).into_owned().collect();
    let param = |k: &str| params.get(k).map(String::as_str);
    let bad = r#"{"code":1,"message":"Session ID unknown"}"#;
    if param("EIO") != Some("4") {
        return respond(&mut stream, "400 Bad Request", "application/json", true, bad).await;
    }
    match (param("transport"), param("sid"), request.method.as_str()) {
        (Some("websocket"), None, "GET") => {
            let Some(key) = request.websocket_key else { return respond(&mut stream, "400 Bad Request", "application/json", true, bad).await };
            let Some((client, sid, rx)) = hub.open(ip, false) else { return respond(&mut stream, "503 Service Unavailable", "text/plain", false, "Too many connections").await };
            let result = websocket(&hub, stream, &key, request.rest, client, sid, rx).await;
            hub.close(client);
            result
        }
        (Some("polling"), None, "GET") => {
            let Some((client, sid, _)) = hub.open(ip, true) else { return respond(&mut stream, "503 Service Unavailable", "text/plain", false, "Too many connections").await };
            heartbeat(hub, client);
            respond(&mut stream, "200 OK", "text/plain", true, &open_packet(&sid)).await
        }
        (Some("polling"), Some(sid), method @ ("GET" | "POST")) => {
            // The session id is this connection's key: only from the address it was given to.
            let found = hub.state().clients.iter().find(|(_, c)| c.polling && c.sid == sid && c.ip == ip).map(|(id, c)| (*id, c.rx.clone()));
            let Some((client, rx)) = found else { return respond(&mut stream, "400 Bad Request", "application/json", true, bad).await };
            if method == "GET" {
                let Ok(mut rx) = rx.try_lock_owned() else {
                    hub.close(client);
                    return respond(&mut stream, "400 Bad Request", "application/json", true, bad).await;
                };
                let Some(mut body) = rx.recv().await else { return respond(&mut stream, "200 OK", "text/plain", true, "1").await };
                while let Ok(packet) = rx.try_recv() {
                    body.push('\x1e');
                    body.push_str(&packet);
                }
                respond(&mut stream, "200 OK", "text/plain", true, &body).await
            } else {
                if request.length > MAX_MESSAGE {
                    hub.close(client);
                    return respond(&mut stream, "413 Payload Too Large", "text/plain", true, "Too large").await;
                }
                let mut body = request.rest;
                let missing = request.length.saturating_sub(body.len());
                let have = body.len();
                body.resize(have + missing, 0);
                tokio::time::timeout(IO_TIMEOUT, stream.read_exact(&mut body[have..])).await??;
                for packet in String::from_utf8_lossy(&body[..request.length]).split('\x1e') {
                    hub.packet(client, packet);
                }
                respond(&mut stream, "200 OK", "text/plain", true, "ok").await
            }
        }
        (Some("polling"), _, "OPTIONS") => respond(&mut stream, "204 No Content", "text/plain", true, "").await,
        _ => respond(&mut stream, "400 Bad Request", "application/json", true, bad).await,
    }
}

async fn websocket(
    hub: &Arc<Hub>,
    mut stream: TcpStream,
    key: &str,
    rest: Vec<u8>,
    client: u64,
    sid: String,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>,
) -> std::io::Result<()> {
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", derive_accept_key(key.as_bytes()));
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(head.as_bytes())).await??;
    let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let (mut write, mut read) = WebSocketStream::from_partially_read(stream, rest, Role::Server, Some(config)).await.split();
    let mut rx = rx.lock_owned().await;
    heartbeat(hub.clone(), client);
    let mut next = Some(open_packet(&sid));
    loop {
        if let Some(packet) = next.take() {
            // A phone that stops reading doesn't hold the connection.
            match tokio::time::timeout(IO_TIMEOUT, write.send(Message::text(packet))).await {
                Ok(Ok(())) => {}
                _ => return Ok(()),
            }
        }
        tokio::select! {
            packet = rx.recv() => match packet {
                Some(packet) => next = Some(packet),
                None => break,
            },
            message = read.next() => match message {
                Some(Ok(Message::Text(text))) => hub.packet(client, &text),
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(std::io::Error::other(e)),
            },
        }
    }
    let _ = tokio::time::timeout(IO_TIMEOUT, write.close()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    type Ws = WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    fn hub(name: &str) -> (Arc<Hub>, Receiver<Event>, SocketAddr, PathBuf) {
        let store = std::env::temp_dir().join(format!("tide-connect-{name}-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&store);
        let (hub, events) = Hub::new(store.clone(), || {});
        // Loopback only: tests must not raise the firewall's prompt.
        let address = hub.start(Ipv4Addr::LOCALHOST, 0).unwrap();
        (hub, events, address, store)
    }

    async fn recv(ws: &mut Ws) -> Option<String> {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("nothing came") {
            Some(Ok(Message::Text(t))) => Some(t.to_string()),
            _ => None,
        }
    }

    async fn connect(address: SocketAddr) -> Ws {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}/socket.io/?EIO=4&transport=websocket")).await.unwrap();
        assert!(recv(&mut ws).await.unwrap().starts_with("0{"));
        ws.send(Message::text("40")).await.unwrap();
        assert!(recv(&mut ws).await.unwrap().starts_with("40{"));
        ws
    }

    async fn emit(ws: &mut Ws, packet: String) {
        ws.send(Message::text(packet)).await.unwrap();
    }

    async fn hello(ws: &mut Ws, payload: Value) -> String {
        emit(ws, format!("427{}", json!(["connect:hello", payload]))).await;
        let reply = recv(ws).await.unwrap();
        let data: Value = serde_json::from_str(reply.strip_prefix("437").unwrap()).unwrap();
        data[0]["data"]["status"].as_str().unwrap().to_owned()
    }

    /// Everything a paired phone may ask, to see what gets through.
    async fn ask_everything(ws: &mut Ws) {
        for (name, payload) in [
            ("connect:command", json!({ "type": "next" })),
            ("connect:search", json!({ "query": "x", "requestId": "1" })),
            ("connect:library", json!({ "requestId": "2" })),
            ("connect:analysis", json!({ "trackIds": ["a"], "requestId": "3" })),
        ] {
            emit(ws, format!("42{}", json!([name, payload]))).await;
        }
    }

    fn token(hub: &Hub) -> String {
        hub.pairing().unwrap().web_url.split_once("token=").unwrap().1.to_owned()
    }

    /// The events so far, once the server has had everything sent before this.
    async fn settled(ws: &mut Ws, events: &Receiver<Event>) -> Vec<Event> {
        emit(ws, format!("429{}", json!(["connect:hello", {}]))).await;
        while !recv(ws).await.unwrap().starts_with("439") {}
        events.try_iter().collect()
    }

    #[tokio::test]
    async fn only_an_approved_phone_is_heard_until_it_is_revoked() {
        let (hub, events, address, store) = hub("pairing");
        let mut ws = connect(address).await;

        // No token, a wrong one, and every request before approval.
        assert_eq!(hello(&mut ws, json!({})).await, "expired");
        assert_eq!(hello(&mut ws, json!({ "token": "guess", "deviceToken": "guess" })).await, "expired");
        ask_everything(&mut ws).await;
        assert!(settled(&mut ws, &events).await.is_empty());

        let pairing = token(&hub);
        assert_eq!(hello(&mut ws, json!({ "token": pairing, "name": "Test\u{202e} phone" })).await, "pending");
        ask_everything(&mut ws).await;
        let before = settled(&mut ws, &events).await;
        assert!(matches!(before.as_slice(), [Event::PairingRequest(n)] if n == "Test phone"), "{before:?}");
        // A state change isn't told to a phone that isn't approved.
        hub.publish(json!({ "secret": 1 }));
        assert!(settled(&mut ws, &events).await.is_empty());

        let pending = hub.pending();
        assert!(hub.approve(&pending[0].id));
        let approved = recv(&mut ws).await.unwrap();
        let approved: Value = serde_json::from_str(&approved[2..]).unwrap();
        assert_eq!(approved[0], "connect:approved");
        let device_token = approved[1]["deviceToken"].as_str().unwrap().to_owned();
        assert!(device_token.len() >= 32);
        let saved = std::fs::read_to_string(&store).unwrap();
        assert!(saved.contains("tokenHash") && !saved.contains(&device_token), "{saved}");

        ask_everything(&mut ws).await;
        assert_eq!(recv(&mut ws).await.unwrap(), r#"42["connect:analysis-results",{"requestId":"3","results":[]}]"#);
        let got = settled(&mut ws, &events).await;
        assert!(matches!(got.as_slice(), [Event::Command(_), Event::Search { .. }, Event::Library { .. }]), "{got:?}");

        // The pairing token is spent: another phone can't use it.
        let mut other = connect(address).await;
        assert_eq!(hello(&mut other, json!({ "token": pairing })).await, "expired");
        // The device token works on a new connection, and after a restart.
        assert_eq!(hello(&mut other, json!({ "deviceToken": device_token })).await, "approved");
        let (reloaded, _) = Hub::new(store.clone(), || {});
        assert_eq!(reloaded.devices().len(), 1);

        let id = hub.devices()[0].id.clone();
        assert!(hub.revoke(&id));
        for ws in [&mut ws, &mut other] {
            // (The state published meanwhile may come first.)
            let mut packet = recv(ws).await.unwrap();
            while packet.starts_with(r#"42["connect:state""#) {
                packet = recv(ws).await.unwrap();
            }
            assert_eq!(packet, r#"42["connect:revoked"]"#);
            assert_eq!(recv(ws).await.unwrap(), "41");
            assert_eq!(recv(ws).await, None);
        }
        let mut again = connect(address).await;
        assert_eq!(hello(&mut again, json!({ "deviceToken": device_token })).await, "expired");
        hub.stop();
        assert_eq!(recv(&mut again).await, None);
        let _ = std::fs::remove_file(store);
    }

    #[tokio::test]
    async fn rejecting_and_expiry_and_new_qr_spend_the_token() {
        let (hub, _events, address, store) = hub("reject");
        let mut ws = connect(address).await;
        let pairing = token(&hub);
        assert_eq!(hello(&mut ws, json!({ "token": pairing })).await, "pending");
        assert!(hub.reject(&hub.pending()[0].id));
        assert_eq!(recv(&mut ws).await.unwrap(), r#"42["connect:rejected"]"#);
        assert_eq!(recv(&mut ws).await.unwrap(), "41");
        let mut ws = connect(address).await;
        assert_eq!(hello(&mut ws, json!({ "token": pairing })).await, "expired");

        let old = token(&hub);
        hub.refresh_pairing();
        assert_ne!(token(&hub), old);
        assert_eq!(hello(&mut ws, json!({ "token": old })).await, "expired");

        let late = token(&hub);
        hub.state().pairings[0].1 = Instant::now().checked_sub(PAIRING_TTL).unwrap();
        assert_eq!(hello(&mut ws, json!({ "token": late })).await, "expired");
        assert!(hub.devices().is_empty());
        hub.stop();
        let _ = std::fs::remove_file(store);
    }

    #[test]
    fn a_pending_request_cant_be_taken_over_from_another_address() {
        let (hub, _events, _, store) = hub("takeover");
        let pairing = token(&hub);
        let ip = |last| IpAddr::V4(Ipv4Addr::new(192, 168, 1, last));
        let join = |from| {
            let (client, _, rx) = hub.open(ip(from), false).unwrap();
            hub.packet(client, "40");
            (client, rx)
        };
        let say = |client, name: &str| hub.packet(client, &format!("42{}", json!(["connect:hello", { "token": pairing, "name": name }])));
        let (owner, _owner_rx) = join(2);
        say(owner, "Mine");
        let (other, _other_rx) = join(3);
        say(other, "Mine");
        let pending = hub.pending();
        assert_eq!((pending.len(), pending[0].ip), (1, ip(2)));
        // The same phone's app taking over from its page still does.
        let (app, _app_rx) = join(2);
        say(app, "App");
        assert_eq!((hub.pending().len(), hub.pending()[0].name.clone()), (1, "App".to_owned()));
        assert!(!hub.state().clients.contains_key(&owner));
        // A short token of the phone's choosing is replaced.
        assert!(hub.approve(&hub.pending()[0].id));
        hub.stop();
        let _ = std::fs::remove_file(store);
    }

    #[test]
    fn connections_from_one_address_are_limited() {
        let (hub, _events, _, store) = hub("limit");
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let kept: Vec<_> = (0..MAX_CLIENTS_PER_IP).map(|_| hub.open(ip, false).unwrap()).collect();
        assert!(hub.open(ip, false).is_none());
        drop(kept);
        hub.stop();
        assert!(hub.open(ip, false).is_none(), "nothing opens once stopped");
        let _ = std::fs::remove_file(store);
    }

    #[test]
    fn strangers_dont_fill_the_server_up() {
        let (hub, _events, _, store) = hub("full");
        let ip = |last| IpAddr::V4(Ipv4Addr::new(192, 168, 1, last));
        let kept: Vec<_> = (0..MAX_CLIENTS).map(|i| hub.open(ip((i / MAX_CLIENTS_PER_IP) as u8), false).unwrap()).collect();
        assert!(hub.open(ip(200), false).is_some());
        assert_eq!(hub.state().clients.len(), MAX_CLIENTS);
        assert!(!hub.state().clients.contains_key(&kept[0].0), "the oldest went");
        hub.stop();
        let _ = std::fs::remove_file(store);
    }

    #[tokio::test]
    async fn an_oversized_message_ends_the_connection() {
        let (hub, events, address, store) = hub("big");
        let mut ws = connect(address).await;
        let _ = ws.send(Message::text(format!("42[\"{}\"]", "a".repeat(MAX_MESSAGE)))).await;
        assert_eq!(recv(&mut ws).await, None);
        assert!(events.try_recv().is_err());
        hub.stop();
        let _ = std::fs::remove_file(store);
    }

    fn http(address: SocketAddr, request: &str, body: &str) -> String {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "{request} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn the_page_is_served_and_long_polling_works() {
        let (hub, _events, address, store) = hub("polling");
        assert!(http(address, "GET /connect?token=x", "").contains("<title>Tide Connect</title>"));
        assert!(http(address, "GET /socket.io/socket.io.js", "").contains("function io()"));
        assert!(http(address, "GET /connect/client.js", "").contains("connect:hello"));
        assert!(http(address, "GET /connect-info", "").contains("\"protocolVersion\":3"));
        assert!(http(address, "GET /../Cargo.toml", "").starts_with("HTTP/1.1 404"));

        let base = "/socket.io/?EIO=4&transport=polling";
        let opened = http(address, &format!("GET {base}"), "");
        let packet: Value = serde_json::from_str(opened.split_once("\r\n\r\n0").unwrap().1).unwrap();
        let session = format!("{base}&sid={}", packet["sid"].as_str().unwrap());
        let body = |answer: String| answer.split_once("\r\n\r\n").unwrap().1.to_owned();
        assert_eq!(body(http(address, &format!("POST {session}"), "40")), "ok");
        assert!(body(http(address, &format!("GET {session}"), "")).starts_with("40{"));
        http(address, &format!("POST {session}"), &format!("420{}\u{1e}3", json!(["connect:hello", {}])));
        assert_eq!(body(http(address, &format!("GET {session}"), "")), r#"430[{"data":{"protocolVersion":1,"status":"expired"},"ok":true}]"#);
        assert!(http(address, &format!("GET {base}&sid=nope"), "").starts_with("HTTP/1.1 400"));
        hub.stop();
        let _ = std::fs::remove_file(store);
    }

    #[test]
    fn real_adapters_come_before_virtual_ones() {
        let list = [
            ("vEthernet (WSL)", [172, 20, 0, 1]),
            ("OpenVPN TAP-Windows6", [10, 8, 0, 2]),
            ("tun0", [10, 9, 0, 2]),
            ("Ethernet 2", [10, 0, 0, 5]),
            ("Wi-Fi", [192, 168, 1, 20]),
            ("Ethernet", [169, 254, 1, 1]),
            ("Loopback", [127, 0, 0, 1]),
        ];
        let found = lan_addresses(list.iter().map(|(n, ip)| (n.to_string(), Ipv4Addr::from(*ip))).collect());
        assert_eq!(found[..2], [Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(10, 0, 0, 5)]);
        assert_eq!(found.len(), 5);
    }
}
