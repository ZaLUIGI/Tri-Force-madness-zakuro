//! a game program's own C, recompiled into its game's library w/ the game's code, see 3dsrecomp's docs/overrides.md

use std::path::{Path, PathBuf};

/// C files a game program wants in one game's library, each a name and its text
#[derive(Clone, Copy)]
pub struct Overrides {
    pub program_id: u64,
    pub files: &'static [(&'static str, &'static str)],
}

impl Overrides {
    /// names these files as they are, FNV-1a over names and texts, the same in every build of Zakuro
    pub fn mark(&self) -> String {
        let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
        for (name, text) in self.files {
            for byte in name.bytes().chain([0]).chain(text.bytes()).chain([0]) {
                hash = (hash ^ byte as u64).wrapping_mul(0x0100_0000_01B3);
            }
        }
        format!("{hash:016x}")
    }

    /// writes the files for 3dsrecomp to read, a folder of their own under dir
    pub fn write(&self, dir: &Path) -> Result<PathBuf, String> {
        let folder = dir.join(format!("{:016X}", self.program_id));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).map_err(|error| format!("could not write the program's code, {error}"))?;
        for (name, text) in self.files {
            std::fs::write(folder.join(name), text).map_err(|error| format!("could not write {name}, {error}"))?;
        }
        Ok(folder)
    }

    /// the library at path was built w/ these files
    pub fn built_into(&self, library: &Path) -> bool {
        std::fs::read_to_string(marker(library)).is_ok_and(|mark| mark.trim() == self.mark())
    }

    /// notes that the library at path was just built w/ these files
    pub fn note_built(&self, library: &Path) {
        if let Err(error) = std::fs::write(marker(library), self.mark()) {
            log::warn!("could not note the program's code next to {}, {error}", library.display());
        }
    }
}

fn marker(library: &Path) -> PathBuf {
    library.with_extension("program")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_is_built_with_the_files_it_was_noted_with() {
        let dir = std::env::temp_dir().join(format!("zakuro-program-code-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let library = dir.join("game.dll");
        let first = Overrides { program_id: 1, files: &[("a.c", "int a;")] };
        let changed = Overrides { program_id: 1, files: &[("a.c", "int b;")] };
        assert!(!first.built_into(&library));
        first.note_built(&library);
        assert!(first.built_into(&library));
        assert!(!changed.built_into(&library));
        let folder = first.write(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("a.c")).unwrap(), "int a;");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
