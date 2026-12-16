//! room codes, like GREEN-OWL-LAMP-42, that players read out or paste
//! the first word and the number find the room on the room server, the two between them are the password its members
//! meet with, which never leaves their programs

use std::fmt;

/// 256 words, so each one is a byte, short and unlike each other to read out
const WORDS: [&str; 256] = [
    "acorn", "amber", "anchor", "apple", "arch", "arrow", "ash", "aspen", "badge", "bake", "bamboo", "banjo", "barn", "basil",
    "beach", "beacon", "bean", "bear", "bell", "berry", "birch", "bison", "blade", "bloom", "boat", "bolt", "bone", "boot",
    "bow", "brick", "bridge", "brook", "broom", "bubble", "bucket", "bud", "bunny", "cabin", "cactus", "cake", "camel",
    "candle", "canoe", "canyon", "cape", "cargo", "carrot", "castle", "cedar", "chalk", "charm", "cherry", "chess", "chime",
    "cider", "clay", "cliff", "cloud", "clover", "coast", "cobra", "comet", "coral", "corn", "cotton", "crab", "crane",
    "crown", "cub", "cupid", "daisy", "dawn", "deer", "delta", "desert", "diver", "dove", "dragon", "drum", "dune", "eagle",
    "echo", "elk", "ember", "emerald", "falcon", "fern", "ferry", "fig", "finch", "flag", "flame", "flint", "flute", "fog",
    "forest", "fox", "frog", "frost", "garden", "gecko", "gem", "ginger", "glade", "globe", "goat", "gold", "goose", "grape",
    "grove", "gull", "harbor", "harp", "hawk", "hazel", "heron", "hill", "honey", "hood", "horn", "iris", "island", "ivory",
    "ivy", "jade", "jam", "jelly", "jewel", "kayak", "kelp", "kettle", "key", "kite", "koala", "lagoon", "lake", "lamp",
    "lantern", "lark", "lava", "leaf", "lemon", "lily", "lime", "lion", "lotus", "lynx", "maple", "marble", "marsh",
    "meadow", "melon", "mint", "mist", "moon", "moose", "moss", "moth", "mule", "nest", "nova", "oak", "oasis", "ocean",
    "olive", "onyx", "opal", "orbit", "orchid", "otter", "owl", "palm", "panda", "pansy", "parrot", "peach", "pearl",
    "pebble", "pepper", "petal", "pine", "plum", "polar", "pond", "poppy", "prism", "pumpkin", "quail", "quartz", "quill",
    "rabbit", "radish", "rain", "raven", "reef", "ridge", "river", "robin", "rocket", "rose", "ruby", "sage", "sail",
    "salmon", "sand", "seal", "shell", "shore", "silver", "sky", "sled", "slope", "snow", "sparrow", "spice", "spruce",
    "star", "stone", "storm", "stream", "sun", "swan", "thistle", "thorn", "thunder", "tiger", "timber", "toad", "topaz",
    "torch", "tulip", "tundra", "turtle", "valley", "velvet", "violet", "volcano", "wagon", "walnut", "whale", "wheat",
    "willow", "wind", "wing", "winter", "wolf", "wren", "yak", "yarn", "zebra", "zinc", "bridle", "cobalt", "tide", "vine",
    "hare",
];

/// how many numbers a room's name takes, two digits
const NUMBERS: u16 = 100;
/// rooms the server can name at once, every first word w/ every number
pub const NAMES: usize = WORDS.len() * NUMBERS as usize;

/// what the room server knows a room by, its first word and number
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomName(u16);

impl RoomName {
    /// the room named by n, n below NAMES
    pub fn nth(n: usize) -> RoomName {
        RoomName((n % NAMES) as u16)
    }

    /// as it goes to the server, GREEN-42
    pub fn text(self) -> String {
        format!("{}-{:02}", WORDS[(self.0 / NUMBERS) as usize].to_uppercase(), self.0 % NUMBERS)
    }

    pub fn parse(text: &str) -> Option<RoomName> {
        let parts = split(text);
        match parts.as_slice() {
            [word, number] => Some(RoomName::of(word, number)?),
            _ => None,
        }
    }

    fn of(word: &str, number: &str) -> Option<RoomName> {
        let word = word_index(word)? as u16;
        let number: u16 = number.parse().ok().filter(|value| *value < NUMBERS && number.len() <= 2)?;
        Some(RoomName(word * NUMBERS + number))
    }
}

/// a whole code: the room's name and the two password words
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
    pub room: RoomName,
    pub password: [u8; 2],
}

impl Code {
    /// reads a code as a player types it: any case, words split by dashes or spaces
    pub fn parse(text: &str) -> Option<Code> {
        let parts = split(text);
        let [first, one, two, number] = parts.as_slice() else { return None };
        Some(Code { room: RoomName::of(first, number)?, password: [word_index(one)?, word_index(two)?] })
    }

    /// what the members meet with, never sent anywhere
    pub fn secret(&self) -> Vec<u8> {
        format!("{}-{}", WORDS[self.password[0] as usize], WORDS[self.password[1] as usize]).into_bytes()
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (word, number) = ((self.room.0 / NUMBERS) as usize, self.room.0 % NUMBERS);
        let [one, two] = self.password.map(|index| WORDS[index as usize].to_uppercase());
        write!(f, "{}-{one}-{two}-{number:02}", WORDS[word].to_uppercase())
    }
}

fn split(text: &str) -> Vec<&str> {
    text.split(|c: char| c == '-' || c.is_whitespace()).filter(|part| !part.is_empty()).collect()
}

fn word_index(word: &str) -> Option<u8> {
    WORDS.iter().position(|known| known.eq_ignore_ascii_case(word)).map(|index| index as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_are_all_different() {
        let mut words = WORDS.to_vec();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), 256);
    }

    #[test]
    fn a_code_reads_back_as_written_or_typed() {
        let code = Code { room: RoomName::nth(5 * 100 + 7), password: [200, 3] };
        assert_eq!(code.to_string(), "ARROW-RUBY-APPLE-07");
        assert_eq!(Code::parse("arrow ruby apple 7"), Some(code));
        assert_eq!(Code::parse(" Arrow-Ruby-Apple-07 "), Some(code));
        assert_eq!(RoomName::parse(&code.room.text()), Some(code.room));
        assert_eq!(Code::parse("arrow-ruby-apple-100"), None);
        assert_eq!(Code::parse("arrow-ruby-nothing-07"), None);
        assert_eq!(Code::parse("arrow-ruby-07"), None);
    }
}
