//! rooms for a title's own local wireless menus: hosting a network opens a public room, the public rooms show in its scans,
//! and joining one of their networks enters that room, all on threads of their own so the game keeps running

use std::net::ToSocketAddrs;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use crate::room::{public_rooms, Connection};
use crate::services::uds::{self, RoomWanted};
use crate::System;

/// the list of public rooms is asked for again this often while the title's wireless is on in no network,
/// twice as long each time it comes back the same, up to LIST_SLOWEST
const LIST_EVERY: Duration = Duration::from_secs(3);
const LIST_SLOWEST: Duration = Duration::from_secs(15);
/// a room opened for the title is left once its wireless has been down this long, the title may start it again soon
const DOWN_FOR: Duration = Duration::from_secs(10);

/// the room server's words for a member w/ a nickname already in the room
pub const NICKNAME_TAKEN: &str = "someone in the room has that nickname";

/// what the program does w/ its room after a frame
pub enum RoomChange {
    /// it's in this room now, opened or entered for the title, system.room already goes thru it
    Joined(Connection),
    /// the room opened for the title isn't needed anymore
    Leave,
    /// the room couldn't be opened or entered, why as the room server or the network said
    Failed(String),
}

pub struct GameRooms {
    nickname: String,
    build: String,
    room: Option<Receiver<Result<Connection, String>>>,
    list: Option<Receiver<Result<Vec<crate::room::Listed>, String>>>,
    listed_at: Option<Instant>,
    list_every: Duration,
    /// the list last taken, to see it change
    last_list: Vec<crate::room::Listed>,
    /// the program's room was opened or entered here, and since when the title's wireless has been down
    ours: bool,
    down_since: Option<Instant>,
    /// the server's name looked up once, on a thread b4 the title needs it: a first lookup can take seconds
    address: Option<String>,
    looking_up: Option<Receiver<Option<String>>>,
}

impl GameRooms {
    pub fn new(nickname: &str, build: &str) -> GameRooms {
        GameRooms { nickname: nickname.to_owned(), build: build.to_owned(), room: None, list: None, listed_at: None, list_every: LIST_EVERY, last_list: Vec::new(), ours: false, down_since: None, address: None, looking_up: None }
    }

    /// the name the next room is opened or entered as
    pub fn set_nickname(&mut self, nickname: &str) {
        if self.nickname != nickname {
            self.nickname = nickname.to_owned();
        }
    }

    /// once a frame, w/ the room server set, if any, and whether the program's in a room now
    pub fn frame(&mut self, system: &mut System, server: Option<&str>, in_room: bool) -> Option<RoomChange> {
        system.services.uds.online = server.is_some();
        if !in_room {
            self.ours = false;
        }
        let named = server?;
        let server = self.address(named);
        let server = server.as_str();
        if let Some(wanted) = uds::room_wanted(system) {
            let public = !uds::take_room_kept(system);
            self.room = (!in_room).then(|| self.connect(server, wanted, public));
        }
        if !in_room && self.room.is_none() {
            if let Some(code) = uds::take_code(system) {
                self.room = Some(self.connect(server, RoomWanted::Enter(code), false));
            }
        }
        if let Some(change) = self.connected(system) {
            return Some(change);
        }
        if !in_room {
            self.list_rooms(system, server);
        }
        self.leave_when_down(system)
    }

    /// the server's address once looked up, its name until then
    fn address(&mut self, named: &str) -> String {
        if let Some(address) = self.looking_up.as_ref().and_then(|looking_up| looking_up.try_recv().ok()) {
            self.looking_up = None;
            self.address = address;
        }
        if self.address.is_none() && self.looking_up.is_none() {
            let (answer, looking_up) = channel();
            let named = named.to_owned();
            std::thread::spawn(move || {
                let address = named.to_socket_addrs().ok().and_then(|mut addresses| addresses.find(|address| address.is_ipv4()));
                let _ = answer.send(address.map(|address| address.to_string()));
            });
            self.looking_up = Some(looking_up);
        }
        self.address.clone().unwrap_or_else(|| named.to_owned())
    }

    fn connect(&self, server: &str, wanted: RoomWanted, public: bool) -> Receiver<Result<Connection, String>> {
        let (answer, room) = channel();
        let (server, nickname, build) = (server.to_owned(), self.nickname.clone(), self.build.clone());
        std::thread::spawn(move || {
            let connection = match wanted {
                RoomWanted::Open => Connection::open_room(&server, &nickname, &build, public),
                RoomWanted::Enter(code) => Connection::enter(&server, &code, &nickname, &build),
            };
            let _ = answer.send(connection);
        });
        room
    }

    fn connected(&mut self, system: &mut System) -> Option<RoomChange> {
        let connection = self.room.as_ref()?.try_recv().ok()?;
        self.room = None;
        match connection {
            Ok(connection) => {
                system.room = Some(connection.link());
                uds::room_ready(system);
                self.ours = true;
                self.down_since = None;
                Some(RoomChange::Joined(connection))
            }
            Err(error) => {
                log::warn!("online: no room for the game's wireless, {error}");
                // the server may have moved
                self.address = None;
                uds::room_failed(system);
                Some(RoomChange::Failed(error))
            }
        }
    }

    fn list_rooms(&mut self, system: &mut System, server: &str) {
        if let Some(listed) = self.list.as_ref().and_then(|list| list.try_recv().ok()) {
            self.list = None;
            match listed {
                Ok(rooms) => {
                    self.list_every = if rooms == self.last_list { (self.list_every * 2).min(LIST_SLOWEST) } else { LIST_EVERY };
                    uds::take_listed(system, rooms.iter().map(|room| (room.code.clone(), room.shown.clone())).collect());
                    self.last_list = rooms;
                }
                Err(error) => {
                    self.list_every = LIST_SLOWEST;
                    log::warn!("online: the public rooms couldn't be listed, {error}");
                }
            }
        }
        if uds::list_wanted(system) {
            // a list that left b4 the scan may miss a team made since
            self.list = None;
            self.listed_at = None;
            self.list_every = LIST_EVERY;
        }
        if !uds::looking(system) {
            // the next time the title looks, it gets a fresh list straight away
            self.listed_at = None;
            self.list_every = LIST_EVERY;
            return;
        }
        let due = self.listed_at.is_none_or(|at| at.elapsed() >= self.list_every);
        if self.list.is_some() || !due {
            return;
        }
        self.listed_at = Some(Instant::now());
        let (answer, list) = channel();
        let (server, build) = (server.to_owned(), self.build.clone());
        std::thread::spawn(move || {
            let _ = answer.send(public_rooms(&server, &build));
        });
        self.list = Some(list);
    }

    fn leave_when_down(&mut self, system: &System) -> Option<RoomChange> {
        if !self.ours || uds::network_up(system) || self.room.is_some() {
            self.down_since = None;
            return None;
        }
        let since = *self.down_since.get_or_insert_with(Instant::now);
        (since.elapsed() >= DOWN_FOR).then(|| {
            self.ours = false;
            self.down_since = None;
            RoomChange::Leave
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the program tells the player to change their name by these words, so the server has to say them
    #[test]
    fn a_nickname_already_in_the_room_is_refused_in_the_servers_words() {
        let server = crate::room::Server::start(0, Default::default(), None).unwrap();
        let address = format!("127.0.0.1:{}", server.port());
        let opened = Connection::open_room(&address, "Linkle", "test", false).unwrap();
        let refused = Connection::enter(&address, opened.code(), "Linkle", "test").err();
        assert_eq!(refused.as_deref(), Some(NICKNAME_TAKEN));
    }
}
