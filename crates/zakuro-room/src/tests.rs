use super::*;
use crate::server::{CONNECTIONS_MOST, SEAT_GONE};

fn server(limits: Limits) -> (Server, String) {
    let server = Server::start(0, limits, None).unwrap();
    let address = format!("127.0.0.1:{}", server.port());
    (server, address)
}

/// waits up to two seconds for done
fn soon(done: impl Fn() -> bool) -> bool {
    for _ in 0..400 {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn wait(link: &Link) -> Vec<(Mac, Vec<u8>)> {
    for _ in 0..400 {
        let got = link.receive();
        if !got.is_empty() {
            return got;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Vec::new()
}

/// the code w/ one password word changed
fn wrong(code: &str) -> String {
    let parsed = Code::parse(code).unwrap();
    Code { password: [parsed.password[0].wrapping_add(1), parsed.password[1]], ..parsed }.to_string()
}

#[test]
fn members_come_in_with_the_code_and_hear_each_other() {
    let (server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    assert!(host.opened());
    assert!(Code::parse(host.code()).is_some(), "{}", host.code());
    let guest = Connection::enter(&address, &host.code().to_lowercase(), "guest", "a").unwrap();
    assert!(!guest.opened());
    assert_ne!(host.mac(), guest.mac());
    assert_eq!(guest.code(), host.code());

    let (to_host, to_guest) = (host.link(), guest.link());
    to_host.send(guest.mac(), b"hello".to_vec());
    to_guest.send(BROADCAST, b"all".to_vec());
    assert_eq!(wait(&to_guest), vec![(host.mac(), b"hello".to_vec())]);
    assert_eq!(wait(&to_host), vec![(guest.mac(), b"all".to_vec())]);

    to_host.note("green #FF8800");
    assert!(soon(|| guest.members().iter().any(|member| member.note == "green #FF8800")));
    assert!(soon(|| guest.members().iter().all(|member| member.ping.is_some_and(|ping| ping < 1000))), "every member's trip gets timed");
    assert!(server.status().contains("rooms = 1\nmembers = 2\n"), "{}", server.status());
}

#[test]
fn a_wrong_code_is_turned_away_and_the_opener_told() {
    let (server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let refused = Connection::enter(&address, &wrong(host.code()), "guesser", "a").err().unwrap_or_default();
    assert!(refused.contains("the code is wrong"), "{refused}");
    assert!(soon(|| host.members().len() == 1), "the guesser has no seat left");
    let notices = std::cell::RefCell::new(Vec::new());
    assert!(soon(|| { notices.borrow_mut().extend(host.notices()); !notices.borrow().is_empty() }));
    assert_eq!(notices.borrow().len(), 1);
    assert!(host.notices().is_empty(), "a notice is told once");
    assert_eq!(server.members().len(), 1);
}

#[test]
fn rooms_turn_away_other_builds_and_taken_nicknames() {
    let (_server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let other = Connection::enter(&address, host.code(), "other", "b").err().unwrap_or_default();
    assert!(other.contains("plays on a and you have b"), "{other}");
    let same = Connection::enter(&address, host.code(), "host", "a").err().unwrap_or_default();
    assert!(same.contains("that nickname"), "{same}");
    let unknown = Connection::enter(&address, "222222", "lost", "a").err().unwrap_or_default();
    assert!(unknown.contains("no room has that code") || unknown.contains("the code is wrong"), "{unknown}");
    assert!(Connection::enter(&address, "not a code", "lost", "a").is_err());
}

#[test]
fn the_opener_sends_a_member_away() {
    let (server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    guest.send_away(host.mac());
    host.send_away(guest.mac());
    assert!(soon(|| !guest.open()));
    assert!(guest.sent_away().is_some_and(|reason| reason.contains("sent you away")));
    assert!(host.open(), "only the opener sends members away");
    assert!(soon(|| server.members().len() == 1));
}

#[test]
fn a_member_who_loses_the_room_gets_back_and_hears_what_was_missed() {
    let (server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    let (to_host, to_guest) = (host.link(), guest.link());
    server.cut();
    // sent while the room is lost, each side's packets all get thru once it's back, in order
    let numbered: Vec<Vec<u8>> = (0..50u8).map(|number| vec![number]).collect();
    for packet in &numbered {
        to_host.send(guest.mac(), packet.clone());
        to_guest.send(host.mac(), packet.clone());
    }
    assert!(soon(|| server.members().iter().all(|member| !member.away) && !host.away() && !guest.away()));
    let gather = |link: &Link| {
        let mut got = Vec::new();
        for _ in 0..400 {
            got.extend(link.receive().into_iter().map(|(_, body)| body));
            if got.len() >= numbered.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        got
    };
    assert_eq!(gather(&to_guest), numbered);
    assert_eq!(gather(&to_host), numbered);
    assert_eq!(server.members().len(), 2);
}

#[test]
fn an_address_gets_few_tries_a_minute() {
    let (_server, address) = server(Limits { tries_per_minute: 2, ..Limits::default() });
    let _first = Connection::open_room(&address, "first", "a", false).unwrap();
    let _second = Connection::open_room(&address, "second", "a", false).unwrap();
    let third = Connection::open_room(&address, "third", "a", false).err().unwrap_or_default();
    assert!(third.contains("too many tries"), "{third}");
}

#[test]
fn a_server_opens_no_more_rooms_than_it_may() {
    let (_server, address) = server(Limits { rooms: 1, ..Limits::default() });
    let _first = Connection::open_room(&address, "first", "a", false).unwrap();
    let second = Connection::open_room(&address, "second", "a", false).err().unwrap_or_default();
    assert!(second.contains("full"), "{second}");
}

#[test]
fn a_spent_month_opens_no_new_rooms_but_keeps_those_open() {
    let (server, address) = server(Limits { month_bytes: 1000, ..Limits::default() });
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    let (to_host, to_guest) = (host.link(), guest.link());
    to_host.send(guest.mac(), vec![0; 2000]);
    assert_eq!(wait(&to_guest).len(), 1);
    let late = Connection::open_room(&address, "late", "a", false).err().unwrap_or_default();
    assert!(late.contains("this month"), "{late}");
    to_guest.send(host.mac(), b"still".to_vec());
    assert_eq!(wait(&to_host), vec![(guest.mac(), b"still".to_vec())]);
    assert!(server.status().contains("bytes = "), "{}", server.status());
}

#[test]
fn a_room_is_reached_by_a_name() {
    let (server, _) = server(Limits::default());
    let host = Connection::open_room(&format!("localhost:{}", server.port()), "host", "a", false).unwrap();
    assert!(host.open(), "a name that gives an IPv6 address first");
}

/// a Hello sent by hand, and the stream w/ the server's answer
fn hello(address: &str, ask: Ask, rejoin: Option<Rejoin>) -> (TcpStream, FromRoom) {
    let mut stream = TcpStream::connect(address).unwrap();
    let hello = ToRoom::Hello { version: VERSION, nickname: "stranger".into(), build: "a".into(), ask, rejoin };
    write(&mut stream, &hello).unwrap();
    let answer = read(&mut stream).unwrap();
    (stream, answer)
}

#[test]
fn a_seat_left_by_a_program_that_stopped_is_given_up_with_its_key() {
    let (_server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let room = host.code()[..3].to_owned();
    let (stream, welcome) = hello(&address, Ask::Enter(room.clone()), None);
    let FromRoom::Welcome { mac, key, .. } = welcome else { panic!("no seat") };
    drop(stream);
    std::thread::sleep(Duration::from_millis(200));
    let kept_out = Connection::enter(&address, host.code(), "stranger", "a").err().unwrap_or_default();
    assert!(kept_out.contains("nickname"), "{kept_out}");
    let guessed = Seat { room: room.clone(), mac, key: key.wrapping_add(1) };
    assert!(give_up_seat(&address, &guessed, "a").is_err(), "a wrong key gives nothing up");
    let seat = Seat { room, mac, key };
    assert_eq!(Seat::parse(&seat.text()), Some(seat.clone()));
    give_up_seat(&address, &seat, "a").unwrap();
    let back = Connection::enter(&address, host.code(), "stranger", "a").unwrap();
    assert_ne!(back.mac(), mac, "a new seat, its packets numbered afresh");
}

#[test]
fn made_up_rejoins_cost_tries_and_tell_nothing() {
    let (_server, address) = server(Limits { tries_per_minute: 3, ..Limits::default() });
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let name = host.code()[..3].to_owned();
    let rejoin = Some(Rejoin { mac: host.mac(), key: 1, received: 0 });
    let answers: Vec<String> = [Ask::Enter(name), Ask::Enter("222".into()), Ask::Enter("223".into())]
        .into_iter()
        .map(|ask| match hello(&address, ask, rejoin).1 {
            FromRoom::Refused(reason) => reason,
            _ => "let in".into(),
        })
        .collect();
    assert!(answers.iter().all(|answer| answer == SEAT_GONE), "{answers:?}");
    let next = Connection::open_room(&address, "next", "a", false).err().unwrap_or_default();
    assert!(next.contains("too many tries"), "{next}");
}

#[test]
fn someone_with_only_the_room_name_is_kept_from_the_room() {
    let (server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", false).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    let name = host.code()[..3].to_owned();
    let (mut stranger, welcome) = hello(&address, Ask::Enter(name), None);
    assert!(matches!(welcome, FromRoom::Welcome { .. }));
    write(&mut stranger, &ToRoom::Note("look at me".into())).unwrap();
    write(&mut stranger, &ToRoom::Packet { to: BROADCAST, body: b"junk".to_vec() }).unwrap();
    guest.link().send(BROADCAST, b"for members".to_vec());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(host.members().len(), 2, "the stranger isn't shown");
    assert!(guest.members().iter().all(|member| member.note.is_empty()));
    assert_eq!(server.status().lines().nth(1), Some("members = 3"));
    stranger.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    while let Ok(message) = read::<FromRoom>(&mut stranger) {
        assert!(!matches!(message, FromRoom::Packet { .. } | FromRoom::Members(_)), "the stranger hears nothing of the room");
    }
}

#[test]
fn public_rooms_are_listed_for_their_build_and_entered_from_the_list() {
    let (_server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", true).unwrap();
    let _private = Connection::open_room(&address, "private", "a", false).unwrap();
    let _other = Connection::open_room(&address, "other", "b", true).unwrap();
    let listed = public_rooms(&address, "a").unwrap();
    assert_eq!(listed, vec![Listed { code: host.code().to_owned(), host: "host".into(), members: 1, most: 4, shown: Vec::new() }]);
    let guest = Connection::enter(&address, &listed[0].code, "guest", "a").unwrap();
    let (to_host, to_guest) = (host.link(), guest.link());
    to_host.send(guest.mac(), b"sealed all the same".to_vec());
    assert_eq!(wait(&to_guest), vec![(host.mac(), b"sealed all the same".to_vec())]);
    assert!(soon(|| public_rooms(&address, "a").unwrap()[0].members == 2));
    assert!(public_rooms(&address, "c").unwrap().is_empty());
}

#[test]
fn a_member_sent_away_cant_come_back() {
    let (_server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", true).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    host.send_away(guest.mac());
    assert!(soon(|| !guest.open()));
    let again = Connection::enter(&address, host.code(), "again", "a").err().unwrap_or_default();
    assert!(again.contains("sent you away"), "{again}");
}

#[test]
fn only_a_public_rooms_opener_shows_it_in_the_list() {
    let (_server, address) = server(Limits::default());
    let host = Connection::open_room(&address, "host", "a", true).unwrap();
    let private = Connection::open_room(&address, "private", "a", false).unwrap();
    let guest = Connection::enter(&address, host.code(), "guest", "a").unwrap();
    // fixed fields, then two tags that fill the frame
    let mut frame = vec![0u8; 12];
    frame.extend_from_slice(&[0xDD, 2, 1, 2, 0xDD, 0]);
    let shown = postcard::to_allocvec(&Shown { mac: host.mac(), channel: 11, frame }).unwrap();
    guest.link().show(shown.clone());
    private.link().show(shown.clone());
    host.link().show(b"not a network".to_vec());
    std::thread::sleep(Duration::from_millis(300));
    assert!(public_rooms(&address, "a").unwrap()[0].shown.is_empty());
    host.link().show(shown.clone());
    assert!(soon(|| public_rooms(&address, "a").unwrap()[0].shown == shown));
    host.link().show(vec![0; crate::SHOWN_MOST + 1]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(public_rooms(&address, "a").unwrap()[0].shown, shown);
}

#[test]
fn a_shown_beacon_has_to_be_filled_by_its_tags() {
    let read = |frame: Vec<u8>| Shown::read(&postcard::to_allocvec(&Shown { mac: [2; 6], channel: 11, frame }).unwrap());
    let mut frame = vec![0u8; 12];
    frame.extend_from_slice(&[0xDD, 2, 1, 2]);
    assert!(read(frame.clone()).is_some());
    frame.push(0xDD);
    assert!(read(frame.clone()).is_none());
    frame.push(9);
    assert!(read(frame).is_none());
    assert!(read(vec![0; 11]).is_none());
}

#[test]
fn an_address_holds_only_so_many_connections() {
    let (_server, address) = server(Limits::default());
    let mut silent: Vec<TcpStream> = (0..CONNECTIONS_MOST).map(|_| TcpStream::connect(&address).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(200));
    assert!(public_rooms(&address, "a").is_err(), "no place left for one more");
    silent.clear();
    assert!(soon(|| public_rooms(&address, "a").is_ok()), "places come back once the connections close");
}

#[test]
fn a_member_who_stops_reading_holds_nobody_up() {
    let (server, address) = server(Limits { room_bytes_per_second: 64 << 20, ..Limits::default() });
    let (_deaf, welcome) = hello(&address, Ask::Open { public: None }, None);
    let FromRoom::Welcome { room, .. } = welcome else { panic!("the room opens") };
    let mut loud = TcpStream::connect(&address).unwrap();
    write(&mut loud, &ToRoom::Hello { version: VERSION, nickname: "loud".into(), build: "a".into(), ask: Ask::Enter(room), rejoin: None }).unwrap();
    let packet = ToRoom::Packet { to: BROADCAST, body: vec![0; 60_000] };
    std::thread::spawn(move || while write(&mut loud, &packet).is_ok() {});
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while server.members().iter().any(|member| !member.away) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = tell.send(());
    });
    // the server is at its busiest while the buffers fill
    std::thread::sleep(Duration::from_secs(2));
    let began = std::time::Instant::now();
    assert!(Connection::open_room(&address, "other", "a", false).is_ok());
    assert!(began.elapsed() < Duration::from_secs(3), "others come in meanwhile");
    assert!(told.recv_timeout(Duration::from_secs(15)).is_ok(), "the one who stopped answering is gone");
}

#[test]
fn packets_kept_for_a_member_stay_within_bounds() {
    let mut sent = Sent::default();
    for number in 0..5u8 {
        sent.keep(number, KEPT_BYTES / 3);
    }
    assert_eq!(sent.after(0).copied().collect::<Vec<_>>(), [2, 3, 4], "the latest stay");
    assert_eq!(sent.after(4).copied().collect::<Vec<_>>(), [4]);
}

#[test]
fn a_member_who_reads_slowly_holds_nobody_up() {
    let (_server, address) = server(Limits { room_bytes_per_second: 64 << 20, ..Limits::default() });
    let quiet = Connection::open_room(&address, "quiet", "a", false).unwrap();
    let (stream, welcome) = hello(&address, Ask::Open { public: None }, None);
    let FromRoom::Welcome { mac, room, key, .. } = welcome else { panic!("the room opens") };
    drop(stream);
    let mut loud = TcpStream::connect(&address).unwrap();
    write(&mut loud, &ToRoom::Hello { version: VERSION, nickname: "loud".into(), build: "a".into(), ask: Ask::Enter(room.clone()), rejoin: None }).unwrap();
    for _ in 0..80 {
        write(&mut loud, &ToRoom::Packet { to: BROADCAST, body: vec![0; 60_000] }).unwrap();
    }
    let mut slow = TcpStream::connect(&address).unwrap();
    let rejoin = Some(Rejoin { mac, key, received: 0 });
    write(&mut slow, &ToRoom::Hello { version: VERSION, nickname: "stranger".into(), build: "a".into(), ask: Ask::Enter(room), rejoin }).unwrap();
    std::thread::spawn(move || {
        let mut some = vec![0; 32 * 1024];
        while std::io::Read::read(&mut slow, &mut some).is_ok_and(|read| read > 0) {
            std::thread::sleep(Duration::from_millis(300));
        }
    });
    let began = std::time::Instant::now();
    while began.elapsed() < Duration::from_secs(12) {
        let asked = std::time::Instant::now();
        assert!(public_rooms(&address, "a").is_ok());
        assert!(asked.elapsed() < Duration::from_secs(1), "the list took {:?}, {:?} in", asked.elapsed(), began.elapsed());
        assert!(!quiet.away(), "another room lost its member");
        std::thread::sleep(Duration::from_millis(200));
    }
}
