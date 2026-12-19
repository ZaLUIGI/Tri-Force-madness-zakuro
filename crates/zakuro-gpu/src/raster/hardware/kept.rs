//! the vertex programs translated for a game and the pipelines drawn with, kept on disk beside its pipeline cache,
//! so a scene seen before draws thru its translations and pipelines from its first frame instead of interpreting
//! its programs on the GPU while they're translated again, then taking all its pipelines from the cache at once

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use ash::vk;

use super::{PipelineKey, ProgramKey, VertexStage, FRAGMENT_CONSTANTS, MOST_PIPELINE_BYTES, SEMANTICS};
use crate::blend::LogicOp;
use crate::raster::fingerprint;

const MAGIC: &[u8; 4] = b"ZKTR";
/// SPIR-V's first word
const SPIRV_MAGIC: u32 = 0x0723_0203;

/// the translator's build and the keys' shape: a file another build made is dropped, its translations could differ
fn stamp() -> u64 {
    let sources: [&[u8]; 5] = [
        include_bytes!("../../shader/glsl.rs"),
        include_bytes!("../../shader/isa.rs"),
        include_bytes!("../../shader/mod.rs"),
        include_bytes!("../hardware.rs"),
        env!("CARGO_PKG_VERSION").as_bytes(),
    ];
    fingerprint(&sources.concat())
}

/// a translation: its GLSL, which modules are shared by, and its SPIR-V
type Kept = (String, Vec<u32>);

/// a pipeline drawn with: its key, a translated program's module left null, and that program
type Drawn = (PipelineKey, Option<ProgramKey>);

pub(super) struct KeptPrograms {
    path: Option<PathBuf>,
    programs: HashMap<ProgramKey, Kept>,
    pipelines: HashSet<Drawn>,
    /// something new was kept since the file was last written
    changed: bool,
    /// held while a thread writes the file, so two never write it at once
    writing: Arc<Mutex<()>>,
}

impl KeptPrograms {
    /// what the file keeps, nothing when there's no file or another build made it, entries that don't check out left out
    pub(super) fn read(path: Option<PathBuf>) -> KeptPrograms {
        let small = path.as_deref().filter(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() <= MOST_PIPELINE_BYTES));
        let bytes = small.and_then(|path| std::fs::read(path).ok()).unwrap_or_default();
        let (programs, pipelines) = decode(&bytes, stamp());
        if !programs.is_empty() {
            log::info!("{} translated vertex programs and {} pipelines kept from the last run", programs.len(), pipelines.len());
        }
        KeptPrograms { path, programs, pipelines, changed: false, writing: Arc::new(Mutex::new(())) }
    }

    pub(super) fn get(&self, key: &ProgramKey) -> Option<Kept> {
        self.programs.get(key).cloned()
    }

    pub(super) fn keep(&mut self, key: ProgramKey, source: &str, words: &[u32]) {
        if self.path.is_some() && !self.programs.contains_key(&key) {
            self.programs.insert(key, (source.to_owned(), words.to_vec()));
            self.changed = true;
        }
    }

    /// the pipelines drawn with in earlier runs
    pub(super) fn pipelines(&self) -> Vec<Drawn> {
        self.pipelines.iter().copied().collect()
    }

    /// a pipeline made for a draw, w/ the program translated for it when it has one
    pub(super) fn drew(&mut self, key: PipelineKey, program: Option<ProgramKey>) {
        let vertex = match key.vertex {
            VertexStage::Translated(_) => VertexStage::Translated(vk::ShaderModule::null()),
            other => other,
        };
        if self.path.is_some() && self.pipelines.insert((PipelineKey { vertex, ..key }, program)) {
            self.changed = true;
        }
    }

    /// writes the file on a thread of its own when something new was kept, thru a file of its own so a run killed
    /// halfway leaves the last one whole
    pub(super) fn save(&mut self) -> Option<JoinHandle<()>> {
        let path = self.path.clone().filter(|_| std::mem::take(&mut self.changed))?;
        let bytes = encode(&self.programs, &self.pipelines, stamp());
        let writing = self.writing.clone();
        Some(std::thread::spawn(move || {
            let _held = writing.lock().unwrap_or_else(PoisonError::into_inner);
            write(&path, &bytes);
        }))
    }
}

fn write(path: &Path, bytes: &[u8]) {
    let partial = path.with_extension(format!("{}.partial", std::process::id()));
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&partial, bytes))
        .and_then(|()| std::fs::rename(&partial, path));
    if let Err(error) = written {
        log::warn!("could not keep the translated programs in {}, {error}", path.display());
        let _ = std::fs::remove_file(&partial);
    }
}

/// the magic and stamp, then how many translations and each one, then how many pipelines and each one,
/// every entry followed by its checksum
fn encode(programs: &HashMap<ProgramKey, Kept>, pipelines: &HashSet<Drawn>, stamp: u64) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(stamp.to_le_bytes());
    let entry = |out: &mut Vec<u8>, write: &dyn Fn(&mut Writer)| {
        let mut writer = Writer(Vec::new());
        write(&mut writer);
        out.extend(&writer.0);
        out.extend(fingerprint(&writer.0).to_le_bytes());
    };
    out.extend((programs.len() as u32).to_le_bytes());
    for (key, (source, words)) in programs {
        entry(&mut out, &|writer| {
            writer.program(key);
            writer.u32(source.len() as u32);
            writer.0.extend(source.as_bytes());
            writer.u32(words.len() as u32);
            words.iter().for_each(|&word| writer.u32(word));
        });
    }
    out.extend((pipelines.len() as u32).to_le_bytes());
    for (key, program) in pipelines {
        entry(&mut out, &|writer| {
            writer.option(key.blend);
            writer.option(key.logic_op.and_then(|op| LogicOp::ALL.iter().position(|&each| each == op)).map(|index| index as u32));
            writer.u32(key.mask);
            writer.u32(key.depth as u32);
            writer.u32(match key.vertex {
                VertexStage::Placed => 0,
                VertexStage::Interpreted => 1,
                VertexStage::Translated(_) => 2,
            });
            if let Some(program) = program {
                writer.program(program);
            }
            key.fragment.iter().for_each(|&constant| writer.u32(constant));
        });
    }
    out
}

fn decode(bytes: &[u8], stamp: u64) -> (HashMap<ProgramKey, Kept>, HashSet<Drawn>) {
    let (mut programs, mut pipelines) = (HashMap::new(), HashSet::new());
    let mut reader = Reader { bytes, at: 0 };
    if reader.take(4) != Some(MAGIC.as_slice()) || reader.u64() != Some(stamp) {
        return (programs, pipelines);
    }
    let Some(count) = reader.u32() else { return (programs, pipelines) };
    for _ in 0..count {
        // bad SPIR-V must never reach the driver
        match reader.checked(Reader::translation) {
            Some(Some((key, kept))) if kept.1.first() == Some(&SPIRV_MAGIC) => {
                programs.insert(key, kept);
            }
            Some(_) => {}
            None => return (programs, pipelines),
        }
    }
    let Some(count) = reader.u32() else { return (programs, pipelines) };
    for _ in 0..count {
        match reader.checked(Reader::pipeline) {
            Some(Some(drawn)) => {
                pipelines.insert(drawn);
            }
            Some(None) => {}
            None => break,
        }
    }
    (programs, pipelines)
}

struct Writer(Vec<u8>);

impl Writer {
    fn u32(&mut self, value: u32) {
        self.0.extend(value.to_le_bytes());
    }

    fn option(&mut self, value: Option<u32>) {
        self.u32(value.is_some() as u32);
        self.u32(value.unwrap_or(0));
    }

    fn program(&mut self, (program, entry_point, semantics): &ProgramKey) {
        self.0.extend(program.to_le_bytes());
        self.u32(*entry_point);
        semantics.iter().for_each(|&semantic| self.u32(semantic));
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let taken = self.bytes.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(taken)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn option(&mut self) -> Option<Option<u32>> {
        let some = self.u32()?;
        let value = self.u32()?;
        Some((some != 0).then_some(value))
    }

    /// an entry and its checksum: none when the file ends first, Some(None) when the entry doesn't check out
    fn checked<T>(&mut self, read: fn(&mut Reader<'a>) -> Option<T>) -> Option<Option<T>> {
        let start = self.at;
        let read = read(self);
        let entry = &self.bytes[start..self.at];
        let checksum = self.u64()?;
        Some(read.filter(|_| checksum == fingerprint(entry)))
    }

    fn program(&mut self) -> Option<ProgramKey> {
        let program = self.u64()?;
        let entry_point = self.u32()?;
        let mut semantics = [0; SEMANTICS];
        for semantic in &mut semantics {
            *semantic = self.u32()?;
        }
        Some((program, entry_point, semantics))
    }

    fn translation(&mut self) -> Option<(ProgramKey, Kept)> {
        let key = self.program()?;
        let length = self.u32()? as usize;
        let source = String::from_utf8(self.take(length)?.to_vec()).ok()?;
        let count = self.u32()? as usize;
        let words = self.take(count.checked_mul(4)?)?.as_chunks::<4>().0.iter().map(|word| u32::from_le_bytes(*word)).collect();
        Some((key, (source, words)))
    }

    fn pipeline(&mut self) -> Option<Drawn> {
        let blend = self.option()?;
        let logic_op = match self.option()? {
            Some(index) => Some(*LogicOp::ALL.get(index as usize)?),
            None => None,
        };
        let mask = self.u32()?;
        let depth = self.u32()? != 0;
        let (vertex, program) = match self.u32()? {
            0 => (VertexStage::Placed, None),
            1 => (VertexStage::Interpreted, None),
            2 => (VertexStage::Translated(vk::ShaderModule::null()), Some(self.program()?)),
            _ => return None,
        };
        let mut fragment = [0; FRAGMENT_CONSTANTS];
        for constant in &mut fragment {
            *constant = self.u32()?;
        }
        Some((PipelineKey { blend, logic_op, mask, depth, vertex, fragment }, program))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programs() -> HashMap<ProgramKey, Kept> {
        let mut programs = HashMap::new();
        programs.insert((7, 3, [1; SEMANTICS]), ("void main() {}".to_owned(), vec![SPIRV_MAGIC, 1, 2]));
        programs.insert((9, 0, [2; SEMANTICS]), ("// another".to_owned(), vec![SPIRV_MAGIC, 5]));
        programs
    }

    fn pipelines() -> HashSet<Drawn> {
        let key = PipelineKey { blend: Some(0x76), logic_op: None, mask: 0xF, depth: true, vertex: VertexStage::Placed, fragment: [3; FRAGMENT_CONSTANTS] };
        let translated = PipelineKey { blend: None, logic_op: Some(LogicOp::Xor), vertex: VertexStage::Translated(vk::ShaderModule::null()), ..key };
        HashSet::from([(key, None), (translated, Some((7, 3, [1; SEMANTICS])))])
    }

    #[test]
    fn what_was_kept_reads_back_as_written() {
        assert_eq!(decode(&encode(&programs(), &pipelines(), 42), 42), (programs(), pipelines()));
    }

    #[test]
    fn another_builds_file_is_dropped() {
        let (programs, pipelines) = decode(&encode(&programs(), &pipelines(), 42), 43);
        assert!(programs.is_empty() && pipelines.is_empty());
    }

    #[test]
    fn a_damaged_or_cut_short_entry_is_left_out() {
        let bytes = encode(&programs(), &HashSet::new(), 42);
        let mut damaged = bytes.clone();
        // a byte of the first translation's GLSL
        damaged[4 + 8 + 4 + 8 + 4 + 4 * SEMANTICS + 4] ^= 1;
        assert_eq!(decode(&damaged, 42).0.len(), 1);
        assert_eq!(decode(&bytes[..bytes.len() - 7], 42).0.len(), 1);
    }
}
