//! the room server: holds rooms open, each the few members its opener let in, and passes what one sends to its target
//! or the rest of the room
//! it knows a room by its name, never by its password, can't open what the members send, keeps to the limits it's
//! given and writes no one's address anywhere

use std::collections::HashMap;
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chacha20poly1305::aead::rand_core::RngCore;
use chacha20poly1305::aead::OsRng;

use crate::code::{Code, RoomName, NAMES};
use crate::{read, write, Ask, FromRoom, Listed, Mac, Member, Sent, Shown, ToRoom, BROADCAST, SHOWN_MOST, GRACE, LET_IN, PATIENCE, PING_EVERY, PING_STEADY, VERSION};

/// what the server holds to, so it can share a small machine w/ other services
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// rooms open at once
    pub rooms: usize,
    /// members in a room, the game plays w/ three
    pub members: usize,
    /// what a room's members may send thru the server each second, all of them together
    pub room_bytes_per_second: u64,
    /// rooms one address may try to open or come into each minute, which also keeps codes from being guessed
    pub tries_per_minute: u32,
    /// what the server passes along in a calendar month before it opens no more rooms, 0 for no end
    pub month_bytes: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { rooms: 100, members: 4, room_bytes_per_second: 256 * 1024, tries_per_minute: 10, month_bytes: 1_000_000_000_000 }
    }
}

/// tries a code that turned out wrong counts as, so guessing runs out of tries fast
const WRONG_CODE_TRIES: u32 = 5;
/// public rooms a list gives at most
const LISTED_MOST: usize = 50;
/// the answer to any rejoin that fails
pub(crate) const SEAT_GONE: &str = "the seat in the room is gone";
/// how often the status file is written
const STATUS_EVERY: Duration = Duration::from_secs(10);

/// a server this program holds open
pub struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    house: Arc<House>,
}

/// everything the server keeps
struct House {
    limits: Limits,
    rooms: Mutex<HashMap<RoomName, Arc<Mutex<Room>>>>,
    /// each address's tries this minute, when the minute began; kept only in memory
    tries: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    month: Mutex<Month>,
    /// where the status goes, and this month's traffic is read back from after a restart
    status: Option<PathBuf>,
    /// what Ping and Pong count time from
    started: Instant,
}

/// what passed thru the server this calendar month
struct Month {
    /// year * 12 + month
    which: u32,
    bytes: u64,
    /// told the log the month's traffic is spent
    spent_told: bool,
}

struct Room {
    name: RoomName,
    /// the member who opened it, who lets others in and can send them away
    opener: Mac,
    /// the program everyone in it runs
    build: String,
    taken: Vec<Seat>,
    /// last part of the next MAC handed out
    next: u32,
    /// bytes the room may still send now, and when that was worked out
    allowance: (f64, Instant),
    opened: Instant,
    /// the password of a room listed for anyone, none for a room only its code gets into
    public: Option<[u8; 2]>,
    /// where those the opener sent away came from, kept out for as long as the room is open
    barred: Vec<IpAddr>,
    /// what the opener shows of a public room in the list
    shown: Vec<u8>,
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
    /// where they came from, only to count their tries
    address: IpAddr,
    /// the opener let them in; till then only the opener hears them, and they hear only the opener
    admitted: bool,
    came: Instant,
}

/// a number no one guesses, for coming back to a seat or naming a room
fn random() -> u64 {
    OsRng.next_u64()
}

/// the calendar month now, year * 12 + month, in UTC
fn this_month() -> u32 {
    let days = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs() / 86_400) as i64;
    // days to a civil date, after Howard Hinnant's days_from_civil turned around
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let month = if month_from_march < 10 { month_from_march + 3 } else { month_from_march - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year * 12 + month - 1) as u32
}

fn month_text(which: u32) -> String {
    format!("{}-{:02}", which / 12, which % 12 + 1)
}

impl Room {
    /// those the opener let in, the only ones members see
    fn members(&self) -> Vec<Member> {
        self.taken.iter().filter(|seat| seat.admitted).map(|seat| seat.member.clone()).collect()
    }

    fn announce(&self) {
        let members = FromRoom::Members(self.members());
        for seat in self.taken.iter().filter(|seat| seat.away.is_none() && seat.admitted) {
            if let Ok(mut stream) = seat.stream.lock() {
                let _ = write(&mut *stream, &members);
            }
        }
    }

    /// lets go of seats kept longer than GRACE, and of those nobody let in in time
    fn let_go(&mut self) {
        let before = self.taken.len();
        self.taken.retain(|seat| {
            let waited_out = !seat.admitted && seat.came.elapsed() > LET_IN + PATIENCE;
            if waited_out {
                if let Ok(mut stream) = seat.stream.lock() {
                    let _ = write(&mut *stream, &FromRoom::Refused("nobody in the room let you in".to_owned()));
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
            seat.away.is_none_or(|since| since.elapsed() < GRACE) && !waited_out
        });
        if self.taken.len() != before {
            self.announce();
        }
    }

    /// spends bytes of the room's allowance, how long the sender should wait b4 sending more
    fn spend(&mut self, bytes: usize, per_second: u64) -> Duration {
        let (left, since) = self.allowance;
        let rate = per_second as f64;
        let left = (left + since.elapsed().as_secs_f64() * rate).min(rate) - bytes as f64;
        self.allowance = (left, Instant::now());
        if left < 0.0 {
            Duration::from_secs_f64(-left / rate)
        } else {
            Duration::ZERO
        }
    }
}

impl House {
    fn now(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    /// counts a try from address, false when it has had all it may this minute
    fn try_from(&self, address: IpAddr, tries: u32) -> bool {
        let Ok(mut all) = self.tries.lock() else { return false };
        all.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(60));
        let (_, count) = all.entry(address).or_insert((Instant::now(), 0));
        *count = count.saturating_add(tries);
        *count <= self.limits.tries_per_minute
    }

    /// counts bytes passed along this month
    fn pass(&self, bytes: u64) {
        if let Ok(mut month) = self.month.lock() {
            let now = this_month();
            if month.which != now {
                *month = Month { which: now, bytes: 0, spent_told: false };
            }
            month.bytes += bytes;
        }
    }

    fn month_spent(&self) -> bool {
        let Ok(mut month) = self.month.lock() else { return true };
        let spent = self.limits.month_bytes > 0 && month.which == this_month() && month.bytes >= self.limits.month_bytes;
        if spent && !month.spent_told {
            month.spent_told = true;
            log::warn!("this month's traffic, {} bytes, is spent, no more rooms open till next month", self.limits.month_bytes);
        }
        spent
    }

    /// a new room for opener, none when the server can't hold another
    fn open(&self, build: &str, public: Option<[u8; 2]>) -> Result<Arc<Mutex<Room>>, String> {
        if self.month_spent() {
            return Err("the room server has used up this month's traffic, new rooms open again next month".to_owned());
        }
        let mut rooms = self.rooms.lock().map_err(|_| "the room server broke".to_owned())?;
        if rooms.len() >= self.limits.rooms.min(NAMES) {
            return Err("the room server is full, try again later".to_owned());
        }
        let name = (0..64).map(|_| RoomName::nth(random() as usize)).find(|name| !rooms.contains_key(name)).ok_or("the room server is full")?;
        let room = Arc::new(Mutex::new(Room {
            name,
            opener: [0; 6],
            build: build.to_owned(),
            taken: Vec::new(),
            next: 1,
            allowance: (self.limits.room_bytes_per_second as f64, Instant::now()),
            opened: Instant::now(),
            public,
            barred: Vec::new(),
            shown: Vec::new(),
        }));
        rooms.insert(name, room.clone());
        log::info!("a room opened, {} open", rooms.len());
        Ok(room)
    }

    /// the public rooms of build w/ room to come in and their opener still there, the fullest first
    fn listed(&self, build: &str) -> Vec<Listed> {
        let rooms: Vec<Arc<Mutex<Room>>> = self.rooms.lock().map(|rooms| rooms.values().cloned().collect()).unwrap_or_default();
        let mut listed: Vec<Listed> = rooms
            .iter()
            .filter_map(|room| {
                let room = room.lock().ok()?;
                let password = room.public.filter(|_| room.build == build)?;
                let host = room.taken.iter().find(|seat| seat.member.mac == room.opener && seat.away.is_none())?;
                let members = room.taken.iter().filter(|seat| seat.admitted).count();
                (room.taken.len() < self.limits.members).then(|| Listed {
                    code: Code { room: room.name, password }.to_string(),
                    host: host.member.nickname.clone(),
                    members: members as u8,
                    most: self.limits.members as u8,
                    shown: room.shown.clone(),
                })
            })
            .collect();
        listed.sort_by_key(|room| std::cmp::Reverse(room.members));
        listed.truncate(LISTED_MOST);
        listed
    }

    fn find(&self, name: &str) -> Option<Arc<Mutex<Room>>> {
        let name = RoomName::parse(name)?;
        self.rooms.lock().ok()?.get(&name).cloned()
    }

    /// closes rooms with nobody in them
    fn sweep(&self) {
        let Ok(mut rooms) = self.rooms.lock() else { return };
        let before = rooms.len();
        // a room just opened has nobody in it till its opener sits down
        rooms.retain(|_, room| room.lock().is_ok_and(|room| !room.taken.is_empty() || room.opened.elapsed() < PATIENCE));
        if rooms.len() != before {
            log::info!("{} room(s) closed, {} open", before - rooms.len(), rooms.len());
        }
    }

    /// the status line: rooms, members, and the month's traffic against what it may pass
    fn status(&self) -> String {
        let rooms: Vec<Arc<Mutex<Room>>> = self.rooms.lock().map(|rooms| rooms.values().cloned().collect()).unwrap_or_default();
        let members: usize = rooms.iter().filter_map(|room| room.lock().ok().map(|room| room.taken.len())).sum();
        let (which, bytes) = self.month.lock().map(|month| (month.which, month.bytes)).unwrap_or((this_month(), 0));
        let limit = match self.limits.month_bytes {
            0 => "no limit".to_owned(),
            limit => format!("{:.1} GB", limit as f64 / 1e9),
        };
        format!(
            "rooms = {}\nmembers = {}\nmonth = {}\nbytes = {}\npassed = {:.3} GB of {limit}\n",
            rooms.len(),
            members,
            month_text(which),
            bytes,
            bytes as f64 / 1e9
        )
    }

    fn write_status(&self) {
        if let Some(file) = &self.status {
            let partial = file.with_extension("new");
            if std::fs::write(&partial, self.status()).and_then(|()| std::fs::rename(&partial, file)).is_err() {
                log::warn!("could not write the status to {}", file.display());
            }
        }
    }
}

/// this month's traffic from a status file written b4 a restart
fn month_from(file: &PathBuf) -> Option<Month> {
    let text = std::fs::read_to_string(file).ok()?;
    let value = |key: &str| text.lines().find_map(|line| line.strip_prefix(key)?.trim_start().strip_prefix('=').map(str::trim));
    let which = this_month();
    (value("month")? == month_text(which)).then(|| Month { which, bytes: value("bytes").and_then(|bytes| bytes.parse().ok()).unwrap_or(0), spent_told: false })
}

impl Server {
    /// opens the server on port (0 for any free one), keeping to limits, w/ its status written to the file, when given
    pub fn start(port: u16, limits: Limits, status: Option<PathBuf>) -> std::io::Result<Server> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let month = status.as_ref().and_then(month_from).unwrap_or(Month { which: this_month(), bytes: 0, spent_told: false });
        let house = Arc::new(House {
            limits,
            rooms: Mutex::new(HashMap::new()),
            tries: Mutex::new(HashMap::new()),
            month: Mutex::new(month),
            status,
            started: Instant::now(),
        });
        let (stopping, taking) = (stop.clone(), house.clone());
        std::thread::Builder::new().name("rooms".into()).spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, address)) => {
                        let (stopping, house) = (stopping.clone(), taking.clone());
                        let _ = std::thread::Builder::new().name("room member".into()).spawn(move || seat(stream, address.ip(), &house, &stopping));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => {
                        log::warn!("the room server stopped taking members, {error}");
                        break;
                    }
                }
            }
        })?;
        let (stopping, keeping) = (stop.clone(), house.clone());
        std::thread::Builder::new().name("room pings".into()).spawn(move || {
            let mut status_at = Instant::now();
            while !stopping.load(Ordering::Relaxed) {
                let rooms: Vec<Arc<Mutex<Room>>> = keeping.rooms.lock().map(|rooms| rooms.values().cloned().collect()).unwrap_or_default();
                let ping = FromRoom::Ping(keeping.now());
                for room in rooms {
                    if let Ok(mut room) = room.lock() {
                        room.let_go();
                        for seat in room.taken.iter().filter(|seat| seat.away.is_none()) {
                            if let Ok(mut stream) = seat.stream.lock() {
                                let _ = write(&mut *stream, &ping);
                            }
                        }
                    }
                }
                keeping.sweep();
                if status_at.elapsed() >= STATUS_EVERY {
                    keeping.write_status();
                    status_at = Instant::now();
                }
                std::thread::sleep(PING_EVERY);
            }
            keeping.write_status();
        })?;
        log::info!("the room server is open on port {port}");
        Ok(Server { port, stop, house })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// rooms, members and the month's traffic, as the status file has them
    pub fn status(&self) -> String {
        self.house.status()
    }

    /// everyone in every room
    pub fn members(&self) -> Vec<Member> {
        let rooms: Vec<Arc<Mutex<Room>>> = self.house.rooms.lock().map(|rooms| rooms.values().cloned().collect()).unwrap_or_default();
        rooms.iter().filter_map(|room| room.lock().ok().map(|room| room.members())).flatten().collect()
    }
}

impl Server {
    /// breaks every member's stream, their seats kept till they come back or the server stops
    pub(crate) fn cut(&self) {
        let rooms: Vec<Arc<Mutex<Room>>> = self.house.rooms.lock().map(|rooms| rooms.values().cloned().collect()).unwrap_or_default();
        for room in rooms {
            if let Ok(room) = room.lock() {
                for seat in &room.taken {
                    if let Ok(stream) = seat.stream.lock() {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                }
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cut();
    }
}

/// why someone can't take a seat in room, none when they can
/// what a member on another version is told, an old game can update itself
fn version_refusal(version: u32) -> Option<&'static str> {
    match version.cmp(&VERSION) {
        std::cmp::Ordering::Less => Some("this version of the game is older than the room server's, update it to play online"),
        std::cmp::Ordering::Greater => Some("the room server is older than this version of the game"),
        std::cmp::Ordering::Equal => None,
    }
}

fn refusal(room: &Room, limits: &Limits, version: u32, nickname: &str, build: &str) -> Option<String> {
    if let Some(reason) = version_refusal(version) {
        Some(reason.to_owned())
    } else if room.build != build {
        Some(format!("the room plays on {} and you have {build}, everyone needs the same", room.build))
    } else if room.taken.len() >= limits.members {
        Some("the room is full".to_owned())
    } else if room.taken.iter().any(|seat| seat.member.nickname == nickname) {
        Some("someone in the room has that nickname".to_owned())
    } else {
        None
    }
}

fn refuse(stream: &mut TcpStream, reason: impl Into<String>) {
    let _ = write(stream, &FromRoom::Refused(reason.into()));
}

/// a member's stay in a room, hello to leaving or losing the room
fn seat(mut stream: TcpStream, address: IpAddr, house: &House, stop: &AtomicBool) {
    // on windows a stream inherits the listener's nonblocking, the member would vanish at the first read w/ nothing to read yet
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(PATIENCE));
    let Ok(ToRoom::Hello { version, nickname, build, ask, rejoin }) = read(&mut stream) else { return };
    let _ = stream.set_read_timeout(None);
    if let Some(reason) = version_refusal(version) {
        return refuse(&mut stream, reason);
    }
    // listing gives only what's public, it costs no try
    if matches!(ask, Ask::List) {
        let _ = write(&mut stream, &FromRoom::Rooms(house.listed(&build)));
        return;
    }
    if rejoin.is_none() && !house.try_from(address, 1) {
        return refuse(&mut stream, "too many tries, wait a minute");
    }
    // a failed rejoin costs a try, and says the same whether the room is there or not
    let seat_gone = |stream: &mut TcpStream| {
        house.try_from(address, 1);
        refuse(stream, SEAT_GONE)
    };
    let found = match &ask {
        Ask::Open { public } => house.open(&build, *public),
        Ask::Enter(name) => house.find(name).ok_or_else(|| "no room has that code, or it closed".to_owned()),
        Ask::List => return,
    };
    if rejoin.is_some() && found.is_err() {
        return seat_gone(&mut stream);
    }
    let room = match found {
        Ok(room) => room,
        Err(reason) => return refuse(&mut stream, reason),
    };
    let Ok(writer) = stream.try_clone() else { return };
    let writer = Arc::new(Mutex::new(writer));
    let mac = {
        let Ok(mut room) = room.lock() else { return };
        let back = rejoin.and_then(|rejoin| room.taken.iter().position(|seat| seat.member.mac == rejoin.mac && seat.key == rejoin.key));
        let opening = matches!(ask, Ask::Open { .. });
        if back.is_none() {
            if rejoin.is_some() {
                return seat_gone(&mut stream);
            }
            // a room its opener left has nobody to let others in
            if !opening && room.taken.is_empty() {
                return refuse(&mut stream, "no room has that code, or it closed");
            }
            if room.barred.contains(&address) {
                return refuse(&mut stream, "the room's opener sent you away");
            }
            if let Some(reason) = refusal(&room, &house.limits, version, &nickname, &build) {
                return refuse(&mut stream, reason);
            }
        }
        let (mac, key, received) = match back {
            Some(index) => (room.taken[index].member.mac, room.taken[index].key, room.taken[index].received),
            None => {
                // locally administered addrs, Z and K, then the member's number
                let number = room.next;
                room.next += 1;
                ([0x02, 0x5A, 0x4B, (number >> 16) as u8, (number >> 8) as u8, number as u8], random(), 0)
            }
        };
        if opening {
            room.opener = mac;
        }
        let welcome = FromRoom::Welcome { mac, room: room.name.text(), opener: room.opener, key, received };
        if write(&mut stream, &welcome).is_err() {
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
                let member = Member { nickname: nickname.clone(), mac, game: String::new(), note: String::new(), ping: None, away: false };
                let seat = Seat { member, stream: writer.clone(), key, away: None, sent: Sent::default(), received: 0, address, admitted: opening, came: Instant::now() };
                room.taken.push(seat);
            }
        }
        room.announce();
        mac
    };
    let mut leaving = false;
    while !stop.load(Ordering::Relaxed) && !leaving {
        let Ok(message) = read::<ToRoom>(&mut stream) else { break };
        let mut wait = Duration::ZERO;
        {
            let Ok(mut room) = room.lock() else { break };
            let Some(index) = room.taken.iter().position(|seat| seat.member.mac == mac) else { break };
            match message {
                ToRoom::Packet { to, body } => {
                    room.taken[index].received += 1;
                    let (admitted, opener) = (room.taken[index].admitted, room.opener);
                    // someone not let in yet talks only w/ the opener, to prove they have the code
                    let hears = |seat: &Seat| match (admitted, seat.admitted) {
                        (true, true) => to == BROADCAST || seat.member.mac == to,
                        (false, _) => seat.member.mac == opener && (to == BROADCAST || to == opener),
                        (true, false) => mac == opener && seat.member.mac == to,
                    };
                    let mut passed = 0;
                    for seat in room.taken.iter_mut().filter(|seat| seat.member.mac != mac && hears(seat)) {
                        let packet = FromRoom::Packet { from: mac, body: body.clone() };
                        // a stream that broke loses what's in it, the member gets it again when back
                        if seat.away.is_none() {
                            if let Ok(mut stream) = seat.stream.lock() {
                                let _ = write(&mut *stream, &packet);
                            }
                        }
                        seat.sent.keep(packet);
                        passed += body.len();
                    }
                    house.pass(passed as u64);
                    wait = room.spend(passed, house.limits.room_bytes_per_second);
                }
                ToRoom::Playing(_) | ToRoom::Note(_) if !room.taken[index].admitted => {}
                ToRoom::LetIn(whom) if room.opener == mac => {
                    if let Some(seat) = room.taken.iter_mut().find(|seat| seat.member.mac == whom) {
                        seat.admitted = true;
                        room.announce();
                    }
                }
                ToRoom::Playing(game) => {
                    room.taken[index].member.game = game;
                    room.announce();
                }
                ToRoom::Pong(sent) => {
                    let trip = (house.now().saturating_sub(sent) / 1000).min(u16::MAX as u64) as u16;
                    let member = &mut room.taken[index].member;
                    if member.ping.is_none_or(|old| old.abs_diff(trip) >= PING_STEADY) {
                        member.ping = Some(trip);
                        room.announce();
                    }
                }
                ToRoom::Show(shown) if room.opener == mac && room.public.is_some() && shown.len() <= SHOWN_MOST && (shown.is_empty() || Shown::read(&shown).is_some()) => {
                    room.shown = shown
                }
                ToRoom::Note(note) => {
                    room.taken[index].member.note = note;
                    room.announce();
                }
                ToRoom::SendAway { mac: whom, wrong_code } if room.opener == mac && whom != mac => {
                    if let Some(gone) = room.taken.iter().position(|seat| seat.member.mac == whom) {
                        let seat = room.taken.remove(gone);
                        // a mistyped code costs tries, only the opener's own choice keeps someone out
                        if wrong_code {
                            house.try_from(seat.address, WRONG_CODE_TRIES);
                        } else {
                            room.barred.push(seat.address);
                        }
                        if let Ok(mut stream) = seat.stream.lock() {
                            let reason = if wrong_code { "the code is wrong" } else { "the room's opener sent you away" };
                            let _ = write(&mut *stream, &FromRoom::Refused(reason.to_owned()));
                            let _ = stream.shutdown(Shutdown::Both);
                        }
                        room.announce();
                    }
                }
                ToRoom::SendAway { .. } | ToRoom::LetIn(_) | ToRoom::Hello { .. } | ToRoom::Show(_) => {}
                ToRoom::Leave => leaving = true,
            }
        }
        // the room sent more than it may, its members wait and the server's traffic stays in bounds
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
    if let Ok(mut room) = room.lock() {
        // a member who came back on another stream already sits there again
        let still_mine = |seat: &Seat| seat.member.mac == mac && Arc::ptr_eq(&seat.stream, &writer);
        if leaving || stop.load(Ordering::Relaxed) {
            room.taken.retain(|seat| !still_mine(seat));
        } else if let Some(seat) = room.taken.iter_mut().find(|seat| still_mine(seat)) {
            (seat.away, seat.member.away) = (Some(Instant::now()), true);
        }
        room.announce();
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_month_is_counted_from_the_calendar() {
        let which = this_month();
        assert!(which / 12 >= 2024, "a year since 2024: {}", month_text(which));
        assert!(month_text(which).len() == 7);
    }

    #[test]
    fn a_room_waits_once_it_sent_more_than_its_share() {
        let mut room = Room { name: RoomName::nth(0), opener: [0; 6], build: String::new(), taken: Vec::new(), next: 1, allowance: (1000.0, Instant::now()), opened: Instant::now(), public: None, barred: Vec::new(), shown: Vec::new() };
        assert_eq!(room.spend(800, 1000), Duration::ZERO);
        let wait = room.spend(700, 1000);
        assert!(wait > Duration::from_millis(400) && wait < Duration::from_millis(600), "{wait:?}");
    }
}
