//! the seat this program has in a room, kept in a file while it's there, so a program that stopped w/o leaving gives
//! it up when it runs again: its player isn't kept out by their own nickname, and the team's host lets go of the old console

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use zakuro_core::room::{self, Connection, Seat};

const FILE: &str = "room-seat.txt";
/// how often the file is written again while in a room, so one written lately belongs to a program still running
const EVERY: Duration = Duration::from_secs(5);
/// a file older than this was left by a program that stopped
const STOPPED: Duration = Duration::from_secs(8);

#[derive(Default)]
pub struct KeptSeat {
    path: Option<PathBuf>,
    written: Option<Instant>,
    looked: bool,
}

impl KeptSeat {
    pub fn new(data_dir: Option<&Path>) -> KeptSeat {
        KeptSeat { path: data_dir.map(|dir| dir.join(FILE)), ..KeptSeat::default() }
    }

    /// each frame: gives up a seat left by an earlier run once, then keeps the file to the room this program is in
    pub fn keep(&mut self, room: Option<&Connection>, server: Option<&str>, build: &str) {
        let Some(path) = &self.path else { return };
        if !self.looked {
            if let Some(server) = server {
                self.looked = true;
                give_up_left(path, server, build);
            }
        }
        match room.filter(|room| room.open()) {
            Some(room) if self.written.is_none_or(|at| at.elapsed() >= EVERY) => {
                let Some(server) = server else { return };
                if let Err(error) = std::fs::write(path, format!("{server}\n{}\n", room.seat().text())) {
                    log::warn!("could not keep the room's seat in {}, {error}", path.display());
                }
                self.written = Some(Instant::now());
            }
            Some(_) => {}
            None if self.written.take().is_some() => {
                let _ = std::fs::remove_file(path);
            }
            None => {}
        }
    }
}

/// the seat in the file an earlier run left, once the file is old enough to say that run stopped and no other program
/// running w/ this data folder wrote it since, while the room still keeps it
fn give_up_left(path: &Path, server: &str, build: &str) {
    let written = |path: &Path| std::fs::metadata(path).and_then(|data| data.modified()).ok();
    let (Ok(text), Some(at)) = (std::fs::read_to_string(path), written(path)) else { return };
    let Some((written_for, seat)) = text.split_once('\n') else { return };
    let Some(seat) = Seat::parse(seat).filter(|_| written_for == server) else { return };
    let (path, server, build) = (path.to_owned(), server.to_owned(), build.to_owned());
    std::thread::spawn(move || {
        let age = || SystemTime::now().duration_since(at).unwrap_or_default();
        std::thread::sleep(STOPPED.saturating_sub(age()));
        if written(&path) != Some(at) || age() >= room::GRACE {
            return;
        }
        let _ = std::fs::remove_file(&path);
        if let Err(error) = room::give_up_seat(&server, &seat, &build) {
            log::info!("the seat left in the room {} is gone already, {error}", seat.room);
        }
    });
}
