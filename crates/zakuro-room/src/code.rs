//! room codes, like K7MQ2X, that players read out or paste
//! the first three letters find the room on the room server, the last three are the password its members meet with,
//! which never leaves their programs

use std::fmt;

/// the letters a code is written in: no 0 or O, no 1 or I, so none is read as another
const LETTERS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
/// letters in a room's name and in its password, each half of a code
const HALF: usize = 3;
/// rooms the server can name at once, every three letters
pub const NAMES: usize = 1 << (5 * HALF);

/// what the room server knows a room by, a code's first three letters
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomName(u16);

impl RoomName {
    /// the room named by n, n below NAMES
    pub fn nth(n: usize) -> RoomName {
        RoomName((n % NAMES) as u16)
    }

    /// as it goes to the server, K7M
    pub fn text(self) -> String {
        written(self.0)
    }

    pub fn parse(text: &str) -> Option<RoomName> {
        let letters = letters(text)?;
        (letters.len() == HALF).then(|| RoomName(value(&letters)))
    }
}

/// a whole code: the room's name and its password
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
    pub room: RoomName,
    pub password: [u8; 2],
}

impl Code {
    /// reads a code as a player types it: any case, w/ dashes or spaces anywhere
    pub fn parse(text: &str) -> Option<Code> {
        let letters = letters(text)?;
        if letters.len() != 2 * HALF {
            return None;
        }
        let (room, password) = letters.split_at(HALF);
        Some(Code { room: RoomName(value(room)), password: value(password).to_le_bytes() })
    }

    /// what the members meet with, never sent anywhere
    pub fn secret(&self) -> Vec<u8> {
        written(u16::from_le_bytes(self.password)).into_bytes()
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}{}", self.room.text(), written(u16::from_le_bytes(self.password)))
    }
}

/// a room's name or password, which takes the low 15 bits, in its three letters
fn written(value: u16) -> String {
    (0..HALF).rev().map(|place| LETTERS[(value >> (5 * place)) as usize & 31] as char).collect()
}

/// each letter's place among LETTERS, dashes and spaces left out, none if one isn't a code's letter
fn letters(text: &str) -> Option<Vec<u16>> {
    text.chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| LETTERS.iter().position(|known| *known as char == c.to_ascii_uppercase()).map(|index| index as u16))
        .collect()
}

fn value(letters: &[u16]) -> u16 {
    letters.iter().fold(0, |value, letter| value << 5 | letter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_reads_back_as_written_or_typed() {
        let code = Code { room: RoomName::nth(5 * 1024 + 7), password: (31u16 * 1024 + 2).to_le_bytes() };
        assert_eq!(code.to_string(), "729Z24");
        assert_eq!(Code::parse("729z24"), Some(code));
        assert_eq!(Code::parse(" 729-Z24 "), Some(code));
        assert_eq!(Code::parse("7 2 9 z 2 4"), Some(code));
        assert_eq!(RoomName::parse(&code.room.text()), Some(code.room));
        assert_eq!(Code::parse("729Z2"), None);
        assert_eq!(Code::parse("729Z245"), None);
        assert_eq!(Code::parse("729Z2O"), None, "no O");
        assert_eq!(Code::parse("hello"), None);
    }

    #[test]
    fn every_code_has_six_letters() {
        assert_eq!(Code { room: RoomName::nth(NAMES - 1), password: [0xFF, 0x7F] }.to_string(), "ZZZZZZ");
        assert_eq!(Code { room: RoomName::nth(0), password: [0, 0] }.to_string(), "222222");
        assert_eq!(NAMES, 32768);
    }
}
