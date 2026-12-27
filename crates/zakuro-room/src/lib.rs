//! rooms, where consoles on different computers meet for local wireless
//! a room lives on a room server (server.rs) every member keeps a TCP connection to; the server hands out MACs and
//! passes what one sends to its target or everyone else
//! members come in w/ the room's code (code.rs) and what they send is sealed (seal.rs), the server only passes it along

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub mod code;
mod seal;
mod server;

use code::{Code, RoomName};
use seal::{Meeting, Opened, RoomKey};
pub use server::{Limits, Server};

pub type Mac = [u8; 6];
/// every member of the room
pub const BROADCAST: Mac = [0xFF; 6];
/// the port a room server listens on unless told otherwise
pub const DEFAULT_PORT: u16 = 24873;
/// servers and members on another version don't meet
const VERSION: u32 = 7;
/// biggest message, a beacon or packet w/ room to spare
const LARGEST: usize = 64 * 1024;
/// how long joining waits for the room server to answer
const PATIENCE: Duration = Duration::from_secs(5);
/// how long coming in waits for the room's opener to let this program in
const LET_IN: Duration = Duration::from_secs(10);
/// how often the room times its trip to each member
const PING_EVERY: Duration = Duration::from_secs(1);
/// a member's ping changing by less than this isn't worth telling everyone
const PING_STEADY: u16 = 3;
/// how long a member who lost the room keeps trying to get back, and the room keeps their seat for them
pub const GRACE: Duration = Duration::from_secs(30);
/// the most packets each side keeps to send again after losing the room, many seconds of a game's traffic
const KEPT_MOST: usize = 4096;
/// the most bytes of them, so a room can't fill the server's memory
const KEPT_BYTES: usize = 2 << 20;

/// coming back to a seat: its MAC and key, and how many packets the member had from the room
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Rejoin {
    mac: Mac,
    key: u64,
    received: u64,
}

/// packets sent, numbered from 1, the latest kept, to send again those the other side never got
struct Sent<T> {
    /// each w/ its number and size
    kept: VecDeque<(u64, usize, T)>,
    count: u64,
    bytes: usize,
}

impl<T> Default for Sent<T> {
    fn default() -> Sent<T> {
        Sent { kept: VecDeque::new(), count: 0, bytes: 0 }
    }
}

impl<T: Clone> Sent<T> {
    fn keep(&mut self, packet: T, bytes: usize) {
        self.count += 1;
        self.bytes += bytes;
        self.kept.push_back((self.count, bytes, packet));
        while self.kept.len() > KEPT_MOST || self.bytes > KEPT_BYTES {
            let Some((_, bytes, _)) = self.kept.pop_front() else { break };
            self.bytes -= bytes;
        }
    }

    /// those after the first received, oldest first
    fn after(&self, received: u64) -> impl Iterator<Item = &T> {
        self.kept.iter().filter(move |(number, ..)| *number > received).map(|(_, _, packet)| packet)
    }
}

/// someone in a room and the game they play
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub nickname: String,
    pub mac: Mac,
    pub game: String,
    /// what the member's program wants the others to know, a line of its own making
    pub note: String,
    /// the time a message takes to the room server and back, in milliseconds, none till it's timed
    pub ping: Option<u16>,
    /// lost the room and on their way back, their seat kept
    pub away: bool,
}

/// the room a member asks for
#[derive(Clone, Serialize, Deserialize)]
enum Ask {
    /// a new one, which they open; public gives its password, to list it for anyone to come into
    Open { public: Option<[u8; 2]> },
    /// the one w/ that name, see code::RoomName
    Enter(String),
    /// the public rooms of the asker's build, answered w/ FromRoom::Rooms, then the server hangs up
    List,
}

/// a public room, as the list shows it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    /// its whole code, for anyone to come in with
    pub code: String,
    /// the opener's nickname
    pub host: String,
    pub members: u8,
    /// how many the room holds
    pub most: u8,
    /// what the opener's program shows of the room, see Link::show
    pub shown: Vec<u8>,
}

/// the most a room's opener may show of it in the list
pub const SHOWN_MOST: usize = 1024;

/// a public room's local wireless network as the list shows it: its host's addr, channel and beacon
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub mac: Mac,
    pub channel: u8,
    /// an 802.11 beacon's body, its fixed fields then its tags
    pub frame: Vec<u8>,
}

impl Shown {
    /// what a room shows, if it reads as one and its beacon's tags fill it exactly, a stranger sends it
    pub fn read(shown: &[u8]) -> Option<Shown> {
        let shown: Shown = postcard::from_bytes(shown).ok()?;
        let mut tags = shown.frame.get(12..)?;
        while !tags.is_empty() {
            let length = *tags.get(1)? as usize;
            tags = tags.get(2 + length..)?;
        }
        Some(shown)
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum ToRoom {
    /// build names the program joining, everyone in a room has to run the same one
    /// rejoin is a seat the member lost and comes back to
    Hello { version: u32, nickname: String, build: String, ask: Ask, rejoin: Option<Rejoin> },
    /// the game the member plays now, none when nothing
    Playing(String),
    Packet { to: Mac, body: Vec<u8> },
    Note(String),
    /// the room's Ping sent back as it came
    Pong(u64),
    /// from the room's opener: the member at mac goes, wrong_code when they came w/ a code that was wrong
    SendAway { mac: Mac, wrong_code: bool },
    /// from the room's opener: the member at mac proved they have the code, the others may hear them
    LetIn(Mac),
    /// the member leaves on purpose, their seat isn't kept
    Leave,
    /// from a public room's opener: what the list shows of the room, up to SHOWN_MOST bytes
    Show(Vec<u8>),
}

#[derive(Clone, Serialize, Deserialize)]
enum FromRoom {
    /// room is the room's name, opener the member who lets others in
    /// key lets the member back into this seat if they lose the room; received counts the member's packets the room has
    Welcome { mac: Mac, room: String, opener: Mac, key: u64, received: u64 },
    Refused(String),
    Rooms(Vec<Listed>),
    Members(Vec<Member>),
    Packet { from: Mac, body: Vec<u8> },
    /// when the room sent it, by its own clock, for the member to send right back
    Ping(u64),
}

fn write<T: Serialize>(stream: &mut impl Write, message: &T) -> std::io::Result<()> {
    stream.write_all(&framed(message)?)
}

/// the message as it goes over the wire, its length first
fn framed<T: Serialize>(message: &T) -> std::io::Result<Vec<u8>> {
    let body = postcard::to_allocvec(message).map_err(std::io::Error::other)?;
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

fn read<T: DeserializeOwned>(stream: &mut impl Read) -> std::io::Result<T> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > LARGEST {
        return Err(std::io::Error::other("a message too large for a room"));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    postcard::from_bytes(&body).map_err(std::io::Error::other)
}

/// this computer's address on its own network, the one others there reach a room server here at
pub fn local_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // connecting a UDP socket sends nothing, it only picks the way out, and so the address it leaves from
    socket.connect("192.0.2.1:9").ok()?;
    socket.local_addr().ok().map(|address| address.ip()).filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
}

/// what the console's side and the program hand the sending thread
enum Out {
    /// the console's own packet, sealed on its way
    Console { to: Mac, body: Vec<u8> },
    Room(ToRoom),
}

/// how far meeting a member has got
enum Meet {
    /// this side's SPAKE2, waiting on the other's
    Started(Meeting),
    /// agreed: the opener waits on the member's proof, the member on the room's key
    Agreed(seal::Shared),
}

/// what the room connection and the console's side share
struct Shared {
    mac: Mac,
    /// the room's code, which members pass on
    code: String,
    /// the room's name on the server, which the code's password is bound to
    name: String,
    opener: Mac,
    /// the code's password, never sent
    secret: Vec<u8>,
    /// what gets back to this program's seat, see Seat
    seat_key: u64,
    /// what the room's packets are sealed w/, none till the opener gives it
    key: Mutex<Option<RoomKey>>,
    meetings: Mutex<HashMap<Mac, Meet>>,
    /// the number of the last packet each member sealed, so one sent again is dropped
    heard: Mutex<HashMap<Mac, u64>>,
    open: AtomicBool,
    members: Mutex<Vec<Member>>,
    /// what came for the console and from whom, oldest first
    inbox: Mutex<VecDeque<(Mac, Vec<u8>)>>,
    /// the stream to the room, none while getting back to it
    stream: Mutex<Option<TcpStream>>,
    /// this side leaves on purpose, or was sent away, it doesn't try to get back
    leaving: AtomicBool,
    /// why the room sent this side away
    refused: Mutex<Option<String>>,
    /// for the opener: who tried to come in w/ a wrong code
    notices: Mutex<Vec<String>>,
    /// the packets this side sent, and how many came, to make up for those a broken stream loses
    sent: Mutex<Sent<ToRoom>>,
    received: AtomicU64,
}

impl Shared {
    fn new(mac: Mac, stream: Option<TcpStream>) -> Shared {
        Shared {
            mac,
            code: String::new(),
            name: String::new(),
            opener: mac,
            secret: Vec::new(),
            seat_key: 0,
            key: Mutex::new(None),
            meetings: Mutex::new(HashMap::new()),
            heard: Mutex::new(HashMap::new()),
            open: AtomicBool::new(true),
            members: Mutex::new(Vec::new()),
            inbox: Mutex::new(VecDeque::new()),
            stream: Mutex::new(stream),
            leaving: AtomicBool::new(false),
            refused: Mutex::new(None),
            notices: Mutex::new(Vec::new()),
            sent: Mutex::new(Sent::default()),
            received: AtomicU64::new(0),
        }
    }

    fn away(&self) -> bool {
        !self.leaving.load(Ordering::Relaxed) && self.stream.lock().is_ok_and(|stream| stream.is_none())
    }

    fn key(&self) -> Option<RoomKey> {
        self.key.lock().ok()?.clone()
    }
}

/// a seat in a room, as the server knows the member in it: the room's name, the member's MAC and the seat's key
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub room: String,
    pub mac: Mac,
    pub key: u64,
}

impl Seat {
    /// the room's name, the MAC and the key, split by spaces
    pub fn text(&self) -> String {
        let mac: String = self.mac.iter().map(|byte| format!("{byte:02X}")).collect();
        format!("{} {mac} {:016X}", self.room, self.key)
    }

    pub fn parse(text: &str) -> Option<Seat> {
        let [room, mac, key] = text.split_whitespace().collect::<Vec<_>>()[..] else { return None };
        let bytes: Vec<u8> = (0..mac.len()).step_by(2).map(|at| u8::from_str_radix(mac.get(at..at + 2)?, 16).ok()).collect::<Option<_>>()?;
        Some(Seat { room: room.to_owned(), mac: bytes.try_into().ok()?, key: u64::from_str_radix(key, 16).ok()? })
    }
}

/// gives up the seat a program that stopped w/o leaving still has, so its player, coming back, isn't kept out by their own
/// nickname, and the others' consoles let go of the old one; the seat is taken back w/o anything the room kept for it,
/// then left
pub fn give_up_seat(server: &str, seat: &Seat, build: &str) -> Result<(), String> {
    let target = server_address(server)?;
    let rejoin = Rejoin { mac: seat.mac, key: seat.key, received: u64::MAX };
    let hello = ToRoom::Hello { version: VERSION, nickname: String::new(), build: build.to_owned(), ask: Ask::Enter(seat.room.clone()), rejoin: Some(rejoin) };
    let mut welcomed = greet(&target, &hello).map_err(|error| match error {
        NoWelcome::Unreachable(reason) | NoWelcome::TurnedAway(reason) => reason,
    })?;
    if welcomed.mac != seat.mac {
        return Err("the room server gave another seat".to_owned());
    }
    write(&mut welcomed.stream, &ToRoom::Leave).map_err(|error| error.to_string())?;
    let _ = welcomed.stream.shutdown(std::net::Shutdown::Write);
    log::info!("gave up the seat left in the room {}", seat.room);
    Ok(())
}

/// why greeting a room server didn't get this program in
enum NoWelcome {
    Unreachable(String),
    TurnedAway(String),
}

/// the server's answer to a greeting: the stream, the MAC handed out, the room's name and opener, the key back to the
/// seat and how many of this side's packets the room has
struct Welcomed {
    stream: TcpStream,
    mac: Mac,
    room: String,
    opener: Mac,
    key: u64,
    received: u64,
}

fn greet(target: &SocketAddr, hello: &ToRoom) -> Result<Welcomed, NoWelcome> {
    let unreachable = |what: &str, error: std::io::Error| NoWelcome::Unreachable(format!("{what}, {error}"));
    let mut stream = TcpStream::connect_timeout(target, PATIENCE).map_err(|error| unreachable("could not reach the room server", error))?;
    let _ = stream.set_nodelay(true);
    write(&mut stream, hello).map_err(|error| unreachable("could not greet the room server", error))?;
    stream.set_read_timeout(Some(PATIENCE)).map_err(|error| unreachable("could not wait for the room server", error))?;
    let welcomed = match read::<FromRoom>(&mut stream) {
        Ok(FromRoom::Welcome { mac, room, opener, key, received }) => Welcomed { stream, mac, room, opener, key, received },
        Ok(FromRoom::Refused(reason)) => return Err(NoWelcome::TurnedAway(reason)),
        Ok(_) => return Err(NoWelcome::Unreachable("the room server answered something else".into())),
        Err(error) => return Err(unreachable("the room server did not answer", error)),
    };
    welcomed.stream.set_read_timeout(None).map_err(|error| unreachable("could not wait for the room server", error))?;
    Ok(welcomed)
}

/// tries to get back into the seat the room keeps, for as long as it keeps it, the stream when that worked
fn come_back(target: &SocketAddr, hello: &ToRoom, key: u64, shared: &Shared) -> Option<TcpStream> {
    if let Ok(mut stream) = shared.stream.lock() {
        *stream = None;
    }
    log::warn!("lost the room, trying to get back");
    let until = Instant::now() + GRACE;
    while Instant::now() < until && !shared.leaving.load(Ordering::Relaxed) {
        let rejoin = Rejoin { mac: shared.mac, key, received: shared.received.load(Ordering::Relaxed) };
        let hello = match hello.clone() {
            ToRoom::Hello { version, nickname, build, .. } => ToRoom::Hello { version, nickname, build, ask: Ask::Enter(shared.name.clone()), rejoin: Some(rejoin) },
            other => other,
        };
        match greet(target, &hello) {
            Ok(welcomed) if welcomed.mac == shared.mac => {
                let mut current = shared.stream.lock().ok()?;
                // what the broken stream lost goes first, then the sends that waited
                let mut writer = &welcomed.stream;
                for packet in shared.sent.lock().ok()?.after(welcomed.received) {
                    let _ = write(&mut writer, packet);
                }
                *current = Some(welcomed.stream.try_clone().ok()?);
                log::info!("back in the room");
                return Some(welcomed.stream);
            }
            Ok(_) | Err(NoWelcome::TurnedAway(_)) => return None,
            Err(NoWelcome::Unreachable(_)) => std::thread::sleep(PING_EVERY),
        }
    }
    None
}

/// the room server at address, `host:port`
fn server_address(address: &str) -> Result<SocketAddr, String> {
    let not = || format!("{} is not a room server's address", address.trim());
    address
        .trim()
        .to_socket_addrs()
        .map_err(|_| not())?
        // servers listen on IPv4, and a name often gives its IPv6 address first
        .min_by_key(SocketAddr::is_ipv6)
        .ok_or_else(not)
}

/// the public rooms on the room server at server that run build, the fullest first
pub fn public_rooms(server: &str, build: &str) -> Result<Vec<Listed>, String> {
    let target = server_address(server)?;
    let hello = ToRoom::Hello { version: VERSION, nickname: String::new(), build: build.to_owned(), ask: Ask::List, rejoin: None };
    let mut stream = TcpStream::connect_timeout(&target, PATIENCE).map_err(|error| format!("could not reach the room server, {error}"))?;
    write(&mut stream, &hello).map_err(|error| format!("could not ask the room server, {error}"))?;
    stream.set_read_timeout(Some(PATIENCE)).map_err(|error| error.to_string())?;
    match read::<FromRoom>(&mut stream) {
        Ok(FromRoom::Rooms(rooms)) => Ok(rooms),
        Ok(FromRoom::Refused(reason)) => Err(reason),
        Ok(_) => Err("the room server answered something else".to_owned()),
        Err(error) => Err(format!("the room server did not answer, {error}")),
    }
}

/// this program in a room
pub struct Connection {
    outbox: Sender<Out>,
    shared: Arc<Shared>,
}

impl Connection {
    /// opens a room on the room server at server (`host:port`) as nickname, build naming this program, see ToRoom::Hello
    /// a public room is listed w/ its code for anyone running the same build
    pub fn open_room(server: &str, nickname: &str, build: &str, public: bool) -> Result<Connection, String> {
        let password = seal::random_password();
        let ask = Ask::Open { public: public.then_some(password) };
        let (connection, name) = Connection::connect(server, nickname, build, ask, Some(RoomKey::new()), |name| {
            Some(Code { room: RoomName::parse(name)?, password })
        })?;
        log::info!("opened the room {name} as {nickname}");
        Ok(connection)
    }

    /// comes into the room w/ code on the room server at server, once its opener lets this program in
    pub fn enter(server: &str, code: &str, nickname: &str, build: &str) -> Result<Connection, String> {
        let code = Code::parse(code).ok_or_else(|| format!("{} is not a room code", code.trim()))?;
        let (connection, _) = Connection::connect(server, nickname, build, Ask::Enter(code.room.text()), None, |_| Some(code))?;
        connection.come_in()?;
        log::info!("came into the room as {nickname}");
        Ok(connection)
    }

    /// greets the server and starts the threads, code makes the room's code from its name
    fn connect(server: &str, nickname: &str, build: &str, ask: Ask, key: Option<RoomKey>, code: impl Fn(&str) -> Option<Code>) -> Result<(Connection, String), String> {
        let target = server_address(server)?;
        let hello = ToRoom::Hello { version: VERSION, nickname: nickname.to_owned(), build: build.to_owned(), ask, rejoin: None };
        let Welcomed { stream, mac, room, opener, key: seat_key, .. } = greet(&target, &hello).map_err(|error| match error {
            NoWelcome::Unreachable(reason) => reason,
            NoWelcome::TurnedAway(reason) => reason,
        })?;
        let code = code(&room).ok_or("the room server named the room oddly")?;
        let mut shared = Shared::new(mac, Some(stream.try_clone().map_err(|error| error.to_string())?));
        (shared.code, shared.name, shared.opener, shared.secret) = (code.to_string(), room.clone(), opener, code.secret());
        shared.key = Mutex::new(key);
        shared.seat_key = seat_key;
        let shared = Arc::new(shared);

        // this side's sends go thru their own thread, the console never waits on the network
        let (outbox, outgoing) = channel::<Out>();
        let sending = shared.clone();
        std::thread::Builder::new()
            .name("room sending".into())
            .spawn(move || {
                let mut key = None;
                let mut number = 0u64;
                for out in outgoing {
                    let message = match out {
                        Out::Console { to, body } => {
                            key = key.or_else(|| sending.key());
                            // nothing goes out unsealed, and nothing's sent b4 the opener gave the key
                            let Some(key) = &key else { continue };
                            number += 1;
                            ToRoom::Packet { to, body: key.seal(sending.mac, number, &body) }
                        }
                        Out::Room(message) => message,
                    };
                    // while getting back to the room what's sent waits, the game sees lag rather than silence
                    loop {
                        let Ok(current) = sending.stream.lock() else { return };
                        if let Some(mut stream) = current.as_ref() {
                            let _ = write(&mut stream, &message);
                            if let ToRoom::Packet { body, .. } = &message {
                                let bytes = body.len();
                                if let Ok(mut sent) = sending.sent.lock() {
                                    sent.keep(message, bytes);
                                }
                            }
                            break;
                        }
                        if !sending.open.load(Ordering::Relaxed) {
                            return;
                        }
                        drop(current);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        let receiving = shared.clone();
        let answering = outbox.clone();
        std::thread::Builder::new()
            .name("room receiving".into())
            .spawn(move || {
                let mut reader = stream;
                loop {
                    while let Ok(message) = read::<FromRoom>(&mut reader) {
                        receive(&receiving, &answering, message);
                    }
                    if receiving.leaving.load(Ordering::Relaxed) {
                        break;
                    }
                    match come_back(&target, &hello, seat_key, &receiving) {
                        Some(stream) => reader = stream,
                        None => break,
                    }
                }
                receiving.open.store(false, Ordering::Relaxed);
                log::info!("left the room");
            })
            .map_err(|error| error.to_string())?;
        Ok((Connection { outbox, shared }, room))
    }

    /// meets the opener and waits till they give the room's key
    fn come_in(&self) -> Result<(), String> {
        let meeting = Meeting::start(&self.shared.secret, &self.shared.name);
        let hello = meeting.hello.clone();
        if let Ok(mut meetings) = self.shared.meetings.lock() {
            meetings.insert(self.shared.opener, Meet::Started(meeting));
        }
        let _ = self.outbox.send(Out::Room(ToRoom::Packet { to: self.shared.opener, body: hello }));
        let until = Instant::now() + LET_IN;
        while Instant::now() < until {
            if self.shared.key().is_some() {
                return Ok(());
            }
            if !self.open() {
                let reason = self.shared.refused.lock().ok().and_then(|reason| reason.clone());
                return Err(reason.unwrap_or_else(|| "the room server closed the room".to_owned()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("nobody in the room let you in, the room's opener may have left".to_owned())
    }

    /// the room's code, for others to come in with
    pub fn code(&self) -> &str {
        &self.shared.code
    }

    pub fn mac(&self) -> Mac {
        self.shared.mac
    }

    /// what proves this program's seat to the server, to give it up if the program stops w/o leaving
    pub fn seat(&self) -> Seat {
        Seat { room: self.shared.name.clone(), mac: self.shared.mac, key: self.shared.seat_key }
    }

    /// this program opened the room, it lets others in and can send them away
    pub fn opened(&self) -> bool {
        self.shared.opener == self.shared.mac
    }

    pub fn open(&self) -> bool {
        self.shared.open.load(Ordering::Relaxed)
    }

    /// lost the room and trying to get back to it
    pub fn away(&self) -> bool {
        self.shared.away()
    }

    /// why the room sent this program away, when it did
    pub fn sent_away(&self) -> Option<String> {
        self.shared.refused.lock().ok()?.clone()
    }

    pub fn members(&self) -> Vec<Member> {
        self.shared.members.lock().map(|members| members.clone()).unwrap_or_default()
    }

    /// tells the room what game this member plays, none for none
    pub fn playing(&self, game: &str) {
        let _ = self.outbox.send(Out::Room(ToRoom::Playing(game.to_owned())));
    }

    /// sends the member at mac out of the room, for the room's opener only
    pub fn send_away(&self, mac: Mac) {
        let _ = self.outbox.send(Out::Room(ToRoom::SendAway { mac, wrong_code: false }));
    }

    /// what the opener should know since the last call, someone trying to come in w/ a wrong code
    pub fn notices(&self) -> Vec<String> {
        self.shared.notices.lock().map(|mut notices| notices.drain(..).collect()).unwrap_or_default()
    }

    /// the console's way into the room, leaves what came b4 it
    pub fn link(&self) -> Link {
        if let Ok(mut inbox) = self.shared.inbox.lock() {
            inbox.clear();
        }
        Link { outbox: self.outbox.clone(), shared: self.shared.clone() }
    }
}

/// what the room sent, handed to the console's side
fn receive(shared: &Shared, answering: &Sender<Out>, message: FromRoom) {
    match message {
        FromRoom::Members(members) => {
            if let Ok(mut known) = shared.members.lock() {
                *known = members;
            }
        }
        FromRoom::Packet { from, body } => {
            shared.received.fetch_add(1, Ordering::Relaxed);
            match seal::open_body(&body) {
                Some(Opened::Data(data)) => deliver(shared, from, &data),
                Some(Opened::Pake(theirs)) => meet(shared, answering, from, &theirs),
                Some(Opened::Proof(proof)) => let_in(shared, answering, from, &proof),
                Some(Opened::Key(sealed)) => take_key(shared, from, &sealed),
                None => {}
            }
        }
        FromRoom::Ping(sent) => {
            let _ = answering.send(Out::Room(ToRoom::Pong(sent)));
        }
        FromRoom::Refused(reason) => {
            // sent away, there's no seat to get back to
            shared.leaving.store(true, Ordering::Relaxed);
            if let Ok(mut refused) = shared.refused.lock() {
                *refused = Some(reason);
            }
        }
        FromRoom::Welcome { .. } | FromRoom::Rooms(_) => {}
    }
}

/// a packet from a member, opened, for the console
fn deliver(shared: &Shared, from: Mac, data: &[u8]) {
    let Some((number, packet)) = shared.key().and_then(|key| key.open(from, data)) else { return };
    let Ok(mut heard) = shared.heard.lock() else { return };
    let last = heard.entry(from).or_insert(0);
    if number <= *last {
        return;
    }
    *last = number;
    if let Ok(mut inbox) = shared.inbox.lock() {
        // a console that stopped taking them doesn't pile them up forever
        if inbox.len() >= 4096 {
            inbox.pop_front();
        }
        inbox.push_back((from, packet));
    }
}

fn send_raw(answering: &Sender<Out>, to: Mac, body: Vec<u8>) {
    let _ = answering.send(Out::Room(ToRoom::Packet { to, body }));
}

/// the other side's SPAKE2: the opener answers a member coming in, the member finishes what it started
fn meet(shared: &Shared, answering: &Sender<Out>, from: Mac, theirs: &[u8]) {
    let Ok(mut meetings) = shared.meetings.lock() else { return };
    if shared.opener == shared.mac {
        let meeting = Meeting::start(&shared.secret, &shared.name);
        let hello = meeting.hello.clone();
        if let Some(agreed) = meeting.finish(theirs) {
            meetings.insert(from, Meet::Agreed(agreed));
            send_raw(answering, from, hello);
        }
    } else if let Some(Meet::Started(meeting)) = meetings.remove(&from) {
        if let Some(agreed) = meeting.finish(theirs) {
            send_raw(answering, from, agreed.proof());
            meetings.insert(from, Meet::Agreed(agreed));
        }
    }
}

/// the opener checks a member's proof, and gives them the room's key or sends them away
fn let_in(shared: &Shared, answering: &Sender<Out>, from: Mac, proof: &[u8]) {
    let Some(Meet::Agreed(agreed)) = shared.meetings.lock().ok().and_then(|mut meetings| meetings.remove(&from)) else { return };
    match (agreed.proves(proof), shared.key()) {
        (true, Some(key)) => {
            send_raw(answering, from, agreed.give(&key));
            let _ = answering.send(Out::Room(ToRoom::LetIn(from)));
        }
        _ => {
            let _ = answering.send(Out::Room(ToRoom::SendAway { mac: from, wrong_code: true }));
            if let Ok(mut notices) = shared.notices.lock() {
                notices.push("Someone tried to come into the room with a wrong code.".to_owned());
            }
        }
    }
}

/// a member takes the room's key from the opener
fn take_key(shared: &Shared, from: Mac, sealed: &[u8]) {
    if from != shared.opener {
        return;
    }
    let Some(Meet::Agreed(agreed)) = shared.meetings.lock().ok().and_then(|mut meetings| meetings.remove(&from)) else { return };
    if let (Some(key), Ok(mut mine)) = (agreed.take(sealed), shared.key.lock()) {
        *mine = Some(key);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shared.leaving.store(true, Ordering::Relaxed);
        self.shared.open.store(false, Ordering::Relaxed);
        if let Ok(stream) = self.shared.stream.lock() {
            if let Some(mut stream) = stream.as_ref() {
                let _ = write(&mut stream, &ToRoom::Leave);
                // closing both ways w/ unread data resets the stream, which can lose the Leave
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    }
}

/// what the console sends into a room and takes out of it
#[derive(Clone)]
pub struct Link {
    outbox: Sender<Out>,
    shared: Arc<Shared>,
}

impl Link {
    pub fn mac(&self) -> Mac {
        self.shared.mac
    }

    /// is the room still there
    pub fn open(&self) -> bool {
        self.shared.open.load(Ordering::Relaxed)
    }

    /// lost the room and trying to get back to it
    pub fn away(&self) -> bool {
        self.shared.away()
    }

    /// sends body to the member at the addr, or everyone
    pub fn send(&self, to: Mac, body: Vec<u8>) {
        let _ = self.outbox.send(Out::Console { to, body });
    }

    /// who's in the room, this program too
    pub fn members(&self) -> Vec<Member> {
        self.shared.members.lock().map(|members| members.clone()).unwrap_or_default()
    }

    /// tells everyone in the room, and whoever joins later, the note
    pub fn note(&self, note: &str) {
        let _ = self.outbox.send(Out::Room(ToRoom::Note(note.to_owned())));
    }

    /// what the list of public rooms shows of this one, when the program opened it
    pub fn show(&self, shown: Vec<u8>) {
        if shown.len() <= SHOWN_MOST {
            let _ = self.outbox.send(Out::Room(ToRoom::Show(shown)));
        }
    }

    /// what came since the last call and from whom
    pub fn receive(&self) -> Vec<(Mac, Vec<u8>)> {
        self.shared.inbox.lock().map(|mut inbox| inbox.drain(..).collect()).unwrap_or_default()
    }

    /// a link w/ no room behind it, hands sends to the other end of the pair, for two consoles in one program
    pub fn pair() -> (Link, Link) {
        let make = |mac: Mac| {
            let shared = Shared::new(mac, None);
            // a pair has no stream to lose or get back
            shared.leaving.store(true, Ordering::Relaxed);
            Arc::new(shared)
        };
        let (first, second) = (make([0x02, 0x5A, 0x4B, 0, 0, 1]), make([0x02, 0x5A, 0x4B, 0, 0, 2]));
        let carry = |from: Arc<Shared>, to: Arc<Shared>| {
            let (outbox, outgoing) = channel::<Out>();
            std::thread::spawn(move || {
                for out in outgoing {
                    if let Out::Console { to: address, body } = out {
                        if address == BROADCAST || address == to.mac {
                            if let Ok(mut inbox) = to.inbox.lock() {
                                inbox.push_back((from.mac, body));
                            }
                        }
                    }
                }
            });
            outbox
        };
        let first_link = Link { outbox: carry(first.clone(), second.clone()), shared: first.clone() };
        let second_link = Link { outbox: carry(second.clone(), first.clone()), shared: second };
        (first_link, second_link)
    }
}

#[cfg(test)]
mod tests;
