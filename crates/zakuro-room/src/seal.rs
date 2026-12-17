//! what keeps a room's traffic between its members, though the room server passes it along
//! - whoever opens a room makes a random key for it
//! - a member coming in proves to the opener, w/ SPAKE2 over the code's password, that they were given the code,
//!   and gets the room's key sealed w/ what SPAKE2 agreed; someone guessing gets one try per join, and the opener sees it
//! - every packet then goes sealed w/ the room's key, XChaCha20-Poly1305, and each member's packets are numbered, so one
//!   read, changed, made up or sent again by anyone without the key is dropped

use chacha20poly1305::aead::rand_core::RngCore;
use chacha20poly1305::aead::{Aead, KeyInit, OsRng};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::Mac;

/// what each packet body starts w/
const DATA: u8 = 0;
const PAKE: u8 = 1;
const PROOF: u8 = 2;
const KEY: u8 = 3;

/// what a member proves w/, sealed w/ what SPAKE2 agreed
const PROOF_TEXT: &[u8] = b"in the room";

/// a packet body that came in, opened
pub enum Opened {
    /// the console's own traffic
    Data(Vec<u8>),
    /// a step of a member coming in
    Pake(Vec<u8>),
    Proof(Vec<u8>),
    Key(Vec<u8>),
}

pub fn open_body(body: &[u8]) -> Option<Opened> {
    let (&kind, rest) = body.split_first()?;
    let rest = rest.to_vec();
    match kind {
        DATA => Some(Opened::Data(rest)),
        PAKE => Some(Opened::Pake(rest)),
        PROOF => Some(Opened::Proof(rest)),
        KEY => Some(Opened::Key(rest)),
        _ => None,
    }
}

fn tagged(kind: u8, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(kind);
    body.extend_from_slice(bytes);
    body
}

/// a room code's password, picked at random, the 15 bits its three letters hold
pub fn random_password() -> [u8; 2] {
    let mut password = [0u8; 2];
    OsRng.fill_bytes(&mut password);
    password[1] &= 0x7F;
    password
}

/// a member's half of SPAKE2, both sides run the same
pub struct Meeting {
    spake: Spake2<Ed25519Group>,
    /// the PAKE body to send the other side
    pub hello: Vec<u8>,
}

impl Meeting {
    /// room names the room, so a code's password can't be tried against another
    pub fn start(secret: &[u8], room: &str) -> Meeting {
        let (spake, message) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(secret), &Identity::new(room.as_bytes()));
        Meeting { spake, hello: tagged(PAKE, &message) }
    }

    /// the key both sides now share, none when the other side's message was broken
    pub fn finish(self, theirs: &[u8]) -> Option<Shared> {
        let key = self.spake.finish(theirs).ok()?;
        Some(Shared(XChaCha20Poly1305::new(Key::from_slice(&key[..32]))))
    }
}

/// what SPAKE2 agreed, used twice: the joiner's proof, then the room's key
pub struct Shared(XChaCha20Poly1305);

impl Shared {
    // each kind is sealed once w/ a fresh key, so the kind can be the nonce
    fn nonce(kind: u8) -> XNonce {
        *XNonce::from_slice(&[kind; 24])
    }

    pub fn proof(&self) -> Vec<u8> {
        tagged(PROOF, &self.0.encrypt(&Shared::nonce(PROOF), PROOF_TEXT).unwrap_or_default())
    }

    /// whoever sent it had the same password
    pub fn proves(&self, proof: &[u8]) -> bool {
        self.0.decrypt(&Shared::nonce(PROOF), proof).is_ok_and(|text| text == PROOF_TEXT)
    }

    pub fn give(&self, room_key: &RoomKey) -> Vec<u8> {
        tagged(KEY, &self.0.encrypt(&Shared::nonce(KEY), room_key.bytes.as_slice()).unwrap_or_default())
    }

    pub fn take(&self, sealed: &[u8]) -> Option<RoomKey> {
        let bytes: [u8; 32] = self.0.decrypt(&Shared::nonce(KEY), sealed).ok()?.try_into().ok()?;
        Some(RoomKey::from(bytes))
    }
}

/// the key a room's packets are sealed w/
#[derive(Clone)]
pub struct RoomKey {
    bytes: [u8; 32],
    cipher: XChaCha20Poly1305,
}

impl RoomKey {
    pub fn new() -> RoomKey {
        RoomKey::from(<[u8; 32]>::from(XChaCha20Poly1305::generate_key(&mut OsRng)))
    }

    fn from(bytes: [u8; 32]) -> RoomKey {
        RoomKey { bytes, cipher: XChaCha20Poly1305::new(Key::from_slice(&bytes)) }
    }

    // a member's MAC and the packet's number, so no two packets in a room share one
    fn nonce(sender: Mac, number: u64) -> XNonce {
        let mut nonce = [0u8; 24];
        nonce[..6].copy_from_slice(&sender);
        nonce[6..14].copy_from_slice(&number.to_le_bytes());
        *XNonce::from_slice(&nonce)
    }

    /// the body for a packet, the sender's numberth
    pub fn seal(&self, sender: Mac, number: u64, packet: &[u8]) -> Vec<u8> {
        let mut body = vec![DATA];
        body.extend_from_slice(&number.to_le_bytes());
        body.extend(self.cipher.encrypt(&RoomKey::nonce(sender, number), packet).unwrap_or_default());
        body
    }

    /// what a packet body from sender holds, and its number, none when it wasn't sealed w/ this key
    pub fn open(&self, sender: Mac, data: &[u8]) -> Option<(u64, Vec<u8>)> {
        let number = u64::from_le_bytes(data.get(..8)?.try_into().ok()?);
        let packet = self.cipher.decrypt(&RoomKey::nonce(sender, number), &data[8..]).ok()?;
        Some((number, packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meet(opener_secret: &[u8], joiner_secret: &[u8]) -> Option<RoomKey> {
        let (opener, joiner) = (Meeting::start(opener_secret, "OWL-42"), Meeting::start(joiner_secret, "OWL-42"));
        let (opener_hello, joiner_hello) = (opener.hello.clone(), joiner.hello.clone());
        let at_opener = opener.finish(&joiner_hello[1..])?;
        let at_joiner = joiner.finish(&opener_hello[1..])?;
        let Some(Opened::Proof(proof)) = open_body(&at_joiner.proof()) else { return None };
        if !at_opener.proves(&proof) {
            return None;
        }
        let room_key = RoomKey::new();
        let Some(Opened::Key(sealed)) = open_body(&at_opener.give(&room_key)) else { return None };
        at_joiner.take(&sealed)
    }

    #[test]
    fn members_w_the_password_get_the_room_key_and_others_dont() {
        assert!(meet(b"ruby-apple", b"ruby-apple").is_some());
        assert!(meet(b"ruby-apple", b"ruby-arch").is_none());
    }

    #[test]
    fn a_packet_opens_only_as_sealed() {
        let key = RoomKey::new();
        let sender = [2, 0, 0, 0, 0, 1];
        let body = key.seal(sender, 7, b"hello");
        let Some(Opened::Data(data)) = open_body(&body) else { panic!("not data") };
        assert_eq!(key.open(sender, &data), Some((7, b"hello".to_vec())));
        assert_eq!(key.open([2, 0, 0, 0, 0, 2], &data), None, "from someone else");
        assert_eq!(RoomKey::new().open(sender, &data), None, "another room's key");
        let mut changed = data.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(key.open(sender, &changed), None, "changed on the way");
    }
}
