//! rooms for a title's own local wireless menus: hosting a network opens a public room, the public rooms show in its scans,
//! and joining one of their networks enters that room, all on threads of their own so the game keeps running

use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use crate::room::{public_rooms, Connection};
use crate::services::uds::{self, RoomWanted};
use crate::System;

/// the list of public rooms is asked for again this often while the title's wireless is on in no network
const LIST_EVERY: Duration = Duration::from_secs(3);
/// a room opened for the title is left once its wireless has been down this long, the title may start it again soon
const DOWN_FOR: Duration = Duration::from_secs(10);

/// what the program does w/ its room after a frame
pub enum RoomChange {
    /// it's in this room now, opened or entered for the title, system.room already goes thru it
    Joined(Connection),
    /// the room opened for the title isn't needed anymore
    Leave,
}

pub struct GameRooms {
    nickname: String,
    build: String,
    room: Option<Receiver<Result<Connection, String>>>,
    list: Option<Receiver<Result<Vec<crate::room::Listed>, String>>>,
    listed_at: Option<Instant>,
    /// the program's room was opened or entered here, and since when the title's wireless has been down
    ours: bool,
    down_since: Option<Instant>,
}

impl GameRooms {
    pub fn new(nickname: &str, build: &str) -> GameRooms {
        GameRooms { nickname: nickname.to_owned(), build: build.to_owned(), room: None, list: None, listed_at: None, ours: false, down_since: None }
    }

    /// once a frame, w/ the room server set, if any, and whether the program's in a room now
    pub fn frame(&mut self, system: &mut System, server: Option<&str>, in_room: bool) -> Option<RoomChange> {
        system.services.uds.online = server.is_some();
        if !in_room {
            self.ours = false;
        }
        let server = server?;
        if let Some(wanted) = uds::room_wanted(system) {
            self.room = (!in_room).then(|| self.connect(server, wanted));
        }
        if let Some(change) = self.connected(system) {
            return Some(change);
        }
        if !in_room {
            self.list_rooms(system, server);
        }
        self.leave_when_down(system)
    }

    fn connect(&self, server: &str, wanted: RoomWanted) -> Receiver<Result<Connection, String>> {
        let (answer, room) = channel();
        let (server, nickname, build) = (server.to_owned(), self.nickname.clone(), self.build.clone());
        std::thread::spawn(move || {
            let connection = match wanted {
                RoomWanted::Open => Connection::open_room(&server, &nickname, &build, true),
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
                uds::room_failed(system);
                None
            }
        }
    }

    fn list_rooms(&mut self, system: &mut System, server: &str) {
        if let Some(listed) = self.list.as_ref().and_then(|list| list.try_recv().ok()) {
            self.list = None;
            match listed {
                Ok(rooms) => uds::take_listed(system, rooms.into_iter().map(|room| (room.code, room.shown)).collect()),
                Err(error) => log::warn!("online: the public rooms couldn't be listed, {error}"),
            }
        }
        let due = self.listed_at.is_none_or(|at| at.elapsed() >= LIST_EVERY);
        if self.list.is_some() || !due || !uds::looking(system) {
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
