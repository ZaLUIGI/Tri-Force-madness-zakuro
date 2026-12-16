//! rooms, where consoles on different computers meet for local wireless
//! a room is a server every member keeps a TCP connection to, it hands out MACs and passes what one sends to its target or everyone else
//! what goes thru is the members' business, the room never peeks

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub type Mac = [u8; 6];
/// every member of the room
pub const BROADCAST: Mac = [0xFF; 6];
/// the port a room listens on unless told otherwise
pub const DEFAULT_PORT: u16 = 24873;
/// rooms and members on another version don't meet
const VERSION: u32 = 3;
/// biggest message, a beacon or packet w/ room to spare
const LARGEST: usize = 64 * 1024;
/// how long joining waits for the room to answer
const PATIENCE: Duration = Duration::from_secs(5);
/// how often the room times its trip to each member
const PING_EVERY: Duration = Duration::from_secs(1);
/// a member's ping changing by less than this isn't worth telling everyone
const PING_STEADY: u16 = 3;
/// how long a member who lost the room keeps trying to get back, and the room keeps their seat for them
const GRACE: Duration = Duration::from_secs(30);
/// the most packets each side keeps to send again after losing the room, many seconds of a game's traffic
const KEPT_MOST: usize = 4096;

/// coming back to a seat: its MAC and key, and how many packets the member had from the room
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Rejoin {
    mac: Mac,
    key: u64,
    received: u64,
}

/// packets sent, numbered from 1, the latest kept, to send again those the other side never got
struct Sent<T> {
    kept: VecDeque<(u64, T)>,
    count: u64,
}

impl<T> Default for Sent<T> {
    fn default() -> Sent<T> {
        Sent { kept: VecDeque::new(), count: 0 }
    }
}

impl<T: Clone> Sent<T> {
    fn keep(&mut self, packet: T) {
        self.count += 1;
        if self.kept.len() >= KEPT_MOST {
            self.kept.pop_front();
        }
        self.kept.push_back((self.count, packet));
    }

    /// those after the first received, oldest first
    fn after(&self, received: u64) -> impl Iterator<Item = &T> {
        self.kept.iter().filter(move |(number, _)| *number > received).map(|(_, packet)| packet)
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
    /// the time a message takes to the room and back, in milliseconds, none till it's timed
    pub ping: Option<u16>,
    /// lost the room and on their way back, their seat kept
    pub away: bool,
}

#[derive(Clone, Serialize, Deserialize)]
enum ToRoom {
    /// build names the program joining, everyone in a room has to run the same one
    /// rejoin is a seat the member lost and comes back to
    Hello { version: u32, nickname: String, password: String, build: String, rejoin: Option<Rejoin> },
    /// the game the member plays now, none when nothing
    Playing(String),
    Packet { to: Mac, body: Vec<u8> },
    Note(String),
    /// the room's Ping sent back as it came
    Pong(u64),
    /// the member leaves on purpose, their seat isn't kept
    Leave,
}

#[derive(Clone, Serialize, Deserialize)]
enum FromRoom {
    /// key lets the member back into this seat if they lose the room; received counts the member's packets the room has
    Welcome { mac: Mac, name: String, key: u64, received: u64 },
    Refused(String),
    Members(Vec<Member>),
    Packet { from: Mac, body: Vec<u8> },
    /// when the room sent it, by its own clock, for the member to send right back
    Ping(u64),
}

fn write<T: Serialize>(stream: &mut impl Write, message: &T) -> std::io::Result<()> {
    let body = postcard::to_allocvec(message).map_err(std::io::Error::other)?;
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(&body);
    stream.write_all(&framed)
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

/// a room this program holds open for others
pub struct Server {
    port: u16,
    /// where others on this computer's network reach it
    here: Option<std::net::IpAddr>,
    stop: Arc<AtomicBool>,
    seats: Arc<Mutex<Seats>>,
}

struct Seats {
    name: String,
    password: String,
    most: usize,
    taken: Vec<Seat>,
    /// last part of the next MAC handed out
    next: u32,
    /// what Ping and Pong count time from
    started: Instant,
    /// the build of the program the first member runs, the one everyone needs
    build: Option<String>,
}

/// a member, the stream they're written thru, and since when they're gone, if they are
struct Seat {
    member: Member,
    stream: Arc<Mutex<TcpStream>>,
    key: u64,
    away: Option<Instant>,
    /// the packets the room sent them
    sent: Sent<FromRoom>,
    /// how many packets came from them
    received: u64,
}

impl Seats {
    fn now(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    /// why someone can't take a seat, none when they can
    fn refusal(&self, version: u32, nickname: &str, password: &str, build: &str) -> Option<String> {
        if version != VERSION {
            Some("the room is for another version of Zakuro".to_owned())
        } else if !self.password.is_empty() && password != self.password {
            Some("the password is wrong".to_owned())
        } else if let Some(theirs) = self.build.as_ref().filter(|theirs| *theirs != build) {
            Some(format!("the room plays on {theirs} and you have {build}, everyone needs the same"))
        } else if self.taken.len() >= self.most {
            Some("the room is full".to_owned())
        } else if self.taken.iter().any(|seat| seat.member.nickname == nickname) {
            Some("someone in the room has that nickname".to_owned())
        } else {
            None
        }
    }

    /// lets go of seats kept longer than GRACE
    fn let_go(&mut self) {
        let before = self.taken.len();
        self.taken.retain(|seat| seat.away.is_none_or(|since| since.elapsed() < GRACE));
        if self.taken.len() != before {
            self.announce();
        }
    }
}

/// this computer's address on its own network, the one others there join a room here with
pub fn local_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // connecting a UDP socket sends nothing, it only picks the way out, and so the address it leaves from
    socket.connect("192.0.2.1:9").ok()?;
    socket.local_addr().ok().map(|address| address.ip()).filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
}

/// a number no one guesses, for coming back to a seat
fn seat_key() -> u64 {
    use std::hash::BuildHasher;
    std::collections::hash_map::RandomState::new().hash_one(std::time::SystemTime::now())
}

impl Seats {
    fn members(&self) -> Vec<Member> {
        self.taken.iter().map(|seat| seat.member.clone()).collect()
    }

    fn announce(&self) {
        let members = FromRoom::Members(self.members());
        for seat in self.taken.iter().filter(|seat| seat.away.is_none()) {
            if let Ok(mut stream) = seat.stream.lock() {
                let _ = write(&mut *stream, &members);
            }
        }
    }
}

impl Server {
    /// opens a room on port (0 for any free one) for up to most members
    pub fn start(port: u16, name: &str, password: &str, most: usize) -> std::io::Result<Server> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let seats = Arc::new(Mutex::new(Seats {
            name: name.to_owned(),
            password: password.to_owned(),
            most: most.max(2),
            taken: Vec::new(),
            next: 1,
            started: Instant::now(),
            build: None,
        }));
        let (stopping, room) = (stop.clone(), seats.clone());
        std::thread::Builder::new().name("room".into()).spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, address)) => {
                        let (stopping, room) = (stopping.clone(), room.clone());
                        let _ = std::thread::Builder::new()
                            .name("room member".into())
                            .spawn(move || seat(stream, address.to_string(), &room, &stopping));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => {
                        log::warn!("the room stopped taking members, {error}");
                        break;
                    }
                }
            }
        })?;
        let (stopping, room) = (stop.clone(), seats.clone());
        std::thread::Builder::new().name("room pings".into()).spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                if let Ok(mut seats) = room.lock() {
                    seats.let_go();
                    let ping = FromRoom::Ping(seats.now());
                    for seat in seats.taken.iter().filter(|seat| seat.away.is_none()) {
                        if let Ok(mut stream) = seat.stream.lock() {
                            let _ = write(&mut *stream, &ping);
                        }
                    }
                }
                std::thread::sleep(PING_EVERY);
            }
        })?;
        log::info!("room {name} open on port {port}");
        Ok(Server { port, here: local_address(), stop, seats })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// the address others on this computer's network join with, `ip:port`
    pub fn address(&self) -> Option<String> {
        self.here.map(|ip| SocketAddr::new(ip, self.port).to_string())
    }

    pub fn members(&self) -> Vec<Member> {
        self.seats.lock().map(|seats| seats.members()).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(seats) = self.seats.lock() {
            for seat in &seats.taken {
                if let Ok(stream) = seat.stream.lock() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        }
    }
}

/// a member's stay in the room, hello to leaving or losing the room
fn seat(mut stream: TcpStream, address: String, seats: &Mutex<Seats>, stop: &AtomicBool) {
    // on windows a stream inherits the listener's nonblocking, the member would vanish at the first read w/ nothing to read yet
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(PATIENCE));
    let Ok(ToRoom::Hello { version, nickname, password, build, rejoin }) = read(&mut stream) else { return };
    let _ = stream.set_read_timeout(None);
    let Ok(writer) = stream.try_clone() else { return };
    let writer = Arc::new(Mutex::new(writer));
    let mac = {
        let Ok(mut room) = seats.lock() else { return };
        let back = rejoin.and_then(|rejoin| room.taken.iter().position(|seat| seat.member.mac == rejoin.mac && seat.key == rejoin.key));
        if back.is_none() {
            if let Some(reason) = room.refusal(version, &nickname, &password, &build) {
                let _ = write(&mut stream, &FromRoom::Refused(reason));
                return;
            }
        }
        let (mac, key, received) = match back {
            Some(index) => (room.taken[index].member.mac, room.taken[index].key, room.taken[index].received),
            None => {
                // locally administered addrs, Z and K, then the member's number
                let number = room.next;
                room.next += 1;
                ([0x02, 0x5A, 0x4B, (number >> 16) as u8, (number >> 8) as u8, number as u8], seat_key(), 0)
            }
        };
        if write(&mut stream, &FromRoom::Welcome { mac, name: room.name.clone(), key, received }).is_err() {
            return;
        }
        match back {
            Some(index) => {
                let seat = &mut room.taken[index];
                (seat.stream, seat.away, seat.member.away) = (writer.clone(), None, false);
                // the game on the other end sees a gap and then all it missed, as over a slow connection
                let received = rejoin.map_or(0, |rejoin| rejoin.received);
                for packet in seat.sent.after(received) {
                    let _ = write(&mut stream, packet);
                }
            }
            None => {
                room.build.get_or_insert(build);
                let member = Member { nickname: nickname.clone(), mac, game: String::new(), note: String::new(), ping: None, away: false };
                room.taken.push(Seat { member, stream: writer.clone(), key, away: None, sent: Sent::default(), received: 0 });
            }
        }
        room.announce();
        mac
    };
    log::info!("{nickname} {} the room from {address}", if rejoin.is_some() { "came back to" } else { "joined" });
    let mut leaving = false;
    while !stop.load(Ordering::Relaxed) && !leaving {
        let Ok(message) = read::<ToRoom>(&mut stream) else { break };
        let Ok(mut room) = seats.lock() else { break };
        let Some(index) = room.taken.iter().position(|seat| seat.member.mac == mac) else { break };
        match message {
            ToRoom::Packet { to, body } => {
                room.taken[index].received += 1;
                for seat in room.taken.iter_mut().filter(|seat| seat.member.mac != mac && (to == BROADCAST || seat.member.mac == to)) {
                    let packet = FromRoom::Packet { from: mac, body: body.clone() };
                    // a stream that broke loses what's in it, the member gets it again when back
                    if seat.away.is_none() {
                        if let Ok(mut stream) = seat.stream.lock() {
                            let _ = write(&mut *stream, &packet);
                        }
                    }
                    seat.sent.keep(packet);
                }
            }
            ToRoom::Playing(game) => {
                room.taken[index].member.game = game;
                room.announce();
            }
            ToRoom::Pong(sent) => {
                let trip = (room.now().saturating_sub(sent) / 1000).min(u16::MAX as u64) as u16;
                let member = &mut room.taken[index].member;
                if member.ping.is_none_or(|old| old.abs_diff(trip) >= PING_STEADY) {
                    member.ping = Some(trip);
                    room.announce();
                }
            }
            ToRoom::Note(note) => {
                room.taken[index].member.note = note;
                room.announce();
            }
            ToRoom::Leave => leaving = true,
            ToRoom::Hello { .. } => {}
        }
    }
    if let Ok(mut room) = seats.lock() {
        // a member who came back on another stream already sits there again
        let still_mine = |seat: &Seat| seat.member.mac == mac && Arc::ptr_eq(&seat.stream, &writer);
        if leaving || stop.load(Ordering::Relaxed) {
            room.taken.retain(|seat| !still_mine(seat));
            log::info!("{nickname} left the room");
        } else if let Some(seat) = room.taken.iter_mut().find(|seat| still_mine(seat)) {
            (seat.away, seat.member.away) = (Some(Instant::now()), true);
            log::info!("{nickname} lost the room, their seat is kept for {} s", GRACE.as_secs());
        }
        room.announce();
    }
}

/// what the room connection and the console's side share
struct Shared {
    mac: Mac,
    room: String,
    open: AtomicBool,
    members: Mutex<Vec<Member>>,
    /// what came for the console and from whom, oldest first
    inbox: Mutex<VecDeque<(Mac, Vec<u8>)>>,
    /// the stream to the room, none while getting back to it
    stream: Mutex<Option<TcpStream>>,
    /// this side leaves on purpose, it doesn't try to get back
    leaving: AtomicBool,
    /// the packets this side sent, and how many came, to make up for those a broken stream loses
    sent: Mutex<Sent<ToRoom>>,
    received: std::sync::atomic::AtomicU64,
}

impl Shared {
    fn new(mac: Mac, room: String, stream: Option<TcpStream>) -> Arc<Shared> {
        Arc::new(Shared {
            mac,
            room,
            open: AtomicBool::new(true),
            members: Mutex::new(Vec::new()),
            inbox: Mutex::new(VecDeque::new()),
            stream: Mutex::new(stream),
            leaving: AtomicBool::new(false),
            sent: Mutex::new(Sent::default()),
            received: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn away(&self) -> bool {
        !self.leaving.load(Ordering::Relaxed) && self.stream.lock().is_ok_and(|stream| stream.is_none())
    }
}

/// why greeting a room didn't get this program in
enum NoWelcome {
    Unreachable(String),
    TurnedAway(String),
}

/// the room's answer to a greeting: the stream, the MAC handed out, the room's name, the key back to the seat
/// and how many of this side's packets the room has
struct Welcomed {
    stream: TcpStream,
    mac: Mac,
    room: String,
    key: u64,
    received: u64,
}

fn greet(target: &SocketAddr, hello: &ToRoom) -> Result<Welcomed, NoWelcome> {
    let unreachable = |what: &str, error: std::io::Error| NoWelcome::Unreachable(format!("{what}, {error}"));
    let mut stream = TcpStream::connect_timeout(target, PATIENCE).map_err(|error| unreachable(&format!("could not reach {target}"), error))?;
    let _ = stream.set_nodelay(true);
    write(&mut stream, hello).map_err(|error| unreachable("could not greet the room", error))?;
    stream.set_read_timeout(Some(PATIENCE)).map_err(|error| unreachable("could not wait for the room", error))?;
    let (mac, room, key, received) = match read::<FromRoom>(&mut stream) {
        Ok(FromRoom::Welcome { mac, name, key, received }) => (mac, name, key, received),
        Ok(FromRoom::Refused(reason)) => return Err(NoWelcome::TurnedAway(reason)),
        Ok(_) => return Err(NoWelcome::Unreachable("the room answered something else".into())),
        Err(error) => return Err(unreachable("the room did not answer", error)),
    };
    stream.set_read_timeout(None).map_err(|error| unreachable("could not wait for the room", error))?;
    Ok(Welcomed { stream, mac, room, key, received })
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
            ToRoom::Hello { version, nickname, password, build, .. } => ToRoom::Hello { version, nickname, password, build, rejoin: Some(rejoin) },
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

/// this program in a room
pub struct Connection {
    outbox: Sender<ToRoom>,
    shared: Arc<Shared>,
}

impl Connection {
    /// joins the room at address (`host:port`) as nickname, build naming this program, see ToRoom::Hello
    pub fn join(address: &str, nickname: &str, password: &str, build: &str) -> Result<Connection, String> {
        let target = address
            .to_socket_addrs()
            .map_err(|error| format!("{address} is not an address, {error}"))?
            // rooms listen on IPv4, and a name often gives its IPv6 address first
            .min_by_key(SocketAddr::is_ipv6)
            .ok_or_else(|| format!("{address} is not an address"))?;
        let hello = ToRoom::Hello { version: VERSION, nickname: nickname.to_owned(), password: password.to_owned(), build: build.to_owned(), rejoin: None };
        let Welcomed { stream, mac, room, key, .. } = greet(&target, &hello).map_err(|error| match error {
            NoWelcome::Unreachable(reason) => reason,
            NoWelcome::TurnedAway(reason) => format!("the room turned you away, {reason}"),
        })?;
        let shared = Shared::new(mac, room, Some(stream.try_clone().map_err(|error| error.to_string())?));

        // this side's sends go thru their own thread, the console never waits on the network
        let (outbox, outgoing) = channel::<ToRoom>();
        let sending = shared.clone();
        std::thread::Builder::new()
            .name("room sending".into())
            .spawn(move || {
                for message in outgoing {
                    // while getting back to the room what's sent waits, the game sees lag rather than silence
                    loop {
                        let Ok(current) = sending.stream.lock() else { return };
                        if let Some(mut stream) = current.as_ref() {
                            let _ = write(&mut stream, &message);
                            if matches!(message, ToRoom::Packet { .. }) {
                                if let Ok(mut sent) = sending.sent.lock() {
                                    sent.keep(message);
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
                    match come_back(&target, &hello, key, &receiving) {
                        Some(stream) => reader = stream,
                        None => break,
                    }
                }
                receiving.open.store(false, Ordering::Relaxed);
                log::info!("left the room");
            })
            .map_err(|error| error.to_string())?;
        log::info!("joined the room {} as {nickname}", shared.room);
        Ok(Connection { outbox, shared })
    }

    /// the room's name
    pub fn room(&self) -> &str {
        &self.shared.room
    }

    pub fn mac(&self) -> Mac {
        self.shared.mac
    }

    pub fn open(&self) -> bool {
        self.shared.open.load(Ordering::Relaxed)
    }

    /// lost the room and trying to get back to it
    pub fn away(&self) -> bool {
        self.shared.away()
    }

    pub fn members(&self) -> Vec<Member> {
        self.shared.members.lock().map(|members| members.clone()).unwrap_or_default()
    }

    /// tells the room what game this member plays, none for none
    pub fn playing(&self, game: &str) {
        let _ = self.outbox.send(ToRoom::Playing(game.to_owned()));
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
fn receive(shared: &Shared, answering: &Sender<ToRoom>, message: FromRoom) {
    match message {
        FromRoom::Members(members) => {
            if let Ok(mut known) = shared.members.lock() {
                *known = members;
            }
        }
        FromRoom::Packet { from, body } => {
            shared.received.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut inbox) = shared.inbox.lock() {
                // a console that stopped taking them doesn't pile them up forever
                if inbox.len() >= 4096 {
                    inbox.pop_front();
                }
                inbox.push_back((from, body));
            }
        }
        FromRoom::Ping(sent) => {
            let _ = answering.send(ToRoom::Pong(sent));
        }
        FromRoom::Welcome { .. } | FromRoom::Refused(_) => {}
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
    outbox: Sender<ToRoom>,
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
        let _ = self.outbox.send(ToRoom::Packet { to, body });
    }

    /// who's in the room, this program too
    pub fn members(&self) -> Vec<Member> {
        self.shared.members.lock().map(|members| members.clone()).unwrap_or_default()
    }

    /// tells everyone in the room, and whoever joins later, the note
    pub fn note(&self, note: &str) {
        let _ = self.outbox.send(ToRoom::Note(note.to_owned()));
    }

    /// what came since the last call and from whom
    pub fn receive(&self) -> Vec<(Mac, Vec<u8>)> {
        self.shared.inbox.lock().map(|mut inbox| inbox.drain(..).collect()).unwrap_or_default()
    }

    /// a link w/ no room behind it, hands sends to the other end of the pair, for two consoles in one program
    pub fn pair() -> (Link, Link) {
        let make = |mac: Mac| {
            let shared = Shared::new(mac, "pair".into(), None);
            // a pair has no stream to lose or get back
            shared.leaving.store(true, Ordering::Relaxed);
            shared
        };
        let (first, second) = (make([0x02, 0x5A, 0x4B, 0, 0, 1]), make([0x02, 0x5A, 0x4B, 0, 0, 2]));
        let carry = |from: Arc<Shared>, to: Arc<Shared>| {
            let (outbox, outgoing) = channel::<ToRoom>();
            std::thread::spawn(move || {
                for message in outgoing {
                    if let ToRoom::Packet { to: address, body } = message {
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
mod tests {
    use super::*;

    /// a room is reached at the address it gives for this computer's network, not only at localhost
    #[test]
    fn a_room_is_reached_at_its_network_address() {
        let server = Server::start(0, "test", "", 4).unwrap();
        // a computer on no network has no such address
        let Some(address) = server.address() else { return };
        let member = Connection::join(&address, "near", "", "a").unwrap();
        assert!(member.open());
        let named = Connection::join(&format!("localhost:{}", server.port()), "named", "", "a").unwrap();
        assert!(named.open(), "a room is reached by a name that gives an IPv6 address first");
    }

    /// two room members get their own addrs, see each other, and what one sends (direct or to everyone) reaches only the other
    #[test]
    fn a_room_passes_packets_between_members() {
        let server = Server::start(0, "test", "", 4).unwrap();
        let address = format!("127.0.0.1:{}", server.port());
        let first = Connection::join(&address, "first", "", "a").unwrap();
        let second = Connection::join(&address, "second", "", "a").unwrap();
        assert_ne!(first.mac(), second.mac());
        assert!(Connection::join(&address, "first", "", "a").is_err(), "a nickname taken");
        let other = Connection::join(&address, "other", "", "b").err().unwrap_or_default();
        assert!(other.contains("plays on a and you have b"), "another build is turned away: {other}");

        let (to_first, to_second) = (first.link(), second.link());
        to_first.send(second.mac(), b"hello".to_vec());
        to_second.send(BROADCAST, b"all".to_vec());
        let wait = |link: &Link| {
            for _ in 0..200 {
                let got = link.receive();
                if !got.is_empty() {
                    return got;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Vec::new()
        };
        assert_eq!(wait(&to_second), vec![(first.mac(), b"hello".to_vec())]);
        assert_eq!(wait(&to_first), vec![(second.mac(), b"all".to_vec())]);
        for _ in 0..200 {
            if first.members().len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(first.members().len(), 2);
        to_first.note("green #FF8800");
        for _ in 0..200 {
            if second.members().iter().any(|member| member.note == "green #FF8800") {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(to_second.members().iter().find(|member| member.mac == first.mac()).map(|member| member.note.as_str()), Some("green #FF8800"));
        let late = Connection::join(&address, "late", "", "a").unwrap();
        for _ in 0..200 {
            if late.members().len() == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(late.members().iter().any(|member| member.note == "green #FF8800"), "a late joiner hears notes made b4 it came");
        for _ in 0..400 {
            if late.members().iter().all(|member| member.ping.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(late.members().iter().all(|member| member.ping.is_some_and(|ping| ping < 1000)), "every member's trip gets timed");
        // the room loses second, who gets back to the same seat and hears the others again
        let lost = {
            let seats = server.seats.lock().unwrap();
            let seat = seats.taken.iter().find(|seat| seat.member.mac == second.mac()).unwrap();
            let _ = seat.stream.lock().unwrap().shutdown(Shutdown::Both);
            seat.stream.clone()
        };
        // sent while second is gone, each side's packets all get thru once it's back, in order
        let numbered: Vec<Vec<u8>> = (0..50u8).map(|number| vec![number]).collect();
        for packet in &numbered {
            to_first.send(second.mac(), packet.clone());
            to_second.send(first.mac(), packet.clone());
        }
        let back_on_another_stream = || {
            let seats = server.seats.lock().unwrap();
            seats.taken.iter().any(|seat| seat.member.mac == second.mac() && seat.away.is_none() && !Arc::ptr_eq(&seat.stream, &lost))
        };
        for _ in 0..400 {
            if back_on_another_stream() && !second.away() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(second.open() && !second.away(), "second got back");
        assert_eq!(server.members().len(), 3, "nobody left while second was away");
        let gather = |link: &Link, from: Mac| {
            let mut got = Vec::new();
            for _ in 0..400 {
                got.extend(link.receive().into_iter().filter(|(sender, _)| *sender == from).map(|(_, body)| body));
                if got.len() >= numbered.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            got
        };
        assert_eq!(gather(&to_second, first.mac()), numbered, "what came for second while it was gone");
        assert_eq!(gather(&to_first, second.mac()), numbered, "what second sent while it was gone");
        to_first.send(second.mac(), b"again".to_vec());
        assert_eq!(wait(&to_second), vec![(first.mac(), b"again".to_vec())]);
        drop(late);
        drop(second);
        for _ in 0..200 {
            if first.members().len() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.members().len(), 1);
    }
}
