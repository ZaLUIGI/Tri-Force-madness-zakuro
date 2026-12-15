//! textures drawn in colours of the player's choosing
//! a title that keeps one picture in several colours (a tunic in green, blue and red, say) gives each copy a slot,
//! the texels where the copies differ take the slot's colour, keeping their shading, the rest stay as they are

use std::collections::HashMap;
use std::sync::Arc;

use crate::raster::{fingerprint, texture_levels};
use crate::texture::{sample_texel, TextureFormat};

/// copies closer than this in every channel count as the same, ETC1 blocks shift a little between them
const SAME: u8 = 24;

/// one copy of a picture
#[derive(Clone)]
struct Variant {
    slot: usize,
    /// one per texel of every size, true where the colour shows
    mask: Vec<bool>,
    /// how bright the masked texels of the largest size are on average, 1 to 255
    brightness: u32,
}

/// the copies known, by size, format and the hash of the largest size's bytes, and each slot's colour
#[derive(Clone, Default)]
pub struct Recolor {
    copies: Arc<HashMap<(u32, u32, TextureFormat, u64), Variant>>,
    colors: Vec<Option<[u8; 3]>>,
}

impl Recolor {
    /// learns a picture from its copies' bytes as memory will hold them, every size, in the PICA's format numbered format,
    /// the first copy taking slot first, the next first + 1 and so on
    pub fn learn(&mut self, copies: &[&[u8]], format: u32, width: u32, height: u32, levels: u32, first: usize) {
        let format = TextureFormat::from_raw(format);
        let decoded: Vec<Vec<[u8; 4]>> = copies.iter().map(|bytes| decode(bytes, format, width, height, levels)).collect();
        let Some(texels) = decoded.first().map(Vec::len).filter(|&count| count > 0 && decoded.iter().all(|copy| copy.len() == count)) else {
            return;
        };
        let mask: Vec<bool> = (0..texels)
            .map(|texel| decoded.iter().any(|copy| copy[texel].iter().zip(&decoded[0][texel]).take(3).any(|(a, b)| a.abs_diff(*b) > SAME)))
            .collect();
        let top = (width * height) as usize;
        let known = Arc::make_mut(&mut self.copies);
        for (index, (bytes, texels)) in copies.iter().zip(&decoded).enumerate() {
            let shown: Vec<u32> = texels[..top].iter().zip(&mask).filter(|(_, &masked)| masked).map(|(texel, _)| luma(*texel)).collect();
            let brightness = (shown.iter().sum::<u32>() / shown.len().max(1) as u32).max(1);
            let key = (width, height, format, fingerprint(&bytes[..texture_bytes(format, width, height)]));
            known.insert(key, Variant { slot: first + index, mask: mask.clone(), brightness });
        }
    }

    /// how many pictures' copies are known
    pub fn known(&self) -> usize {
        self.copies.len()
    }

    /// the slots' colours, none leaving a slot as the title draws it
    pub fn set_colors(&mut self, colors: Vec<Option<[u8; 3]>>) {
        self.colors = colors;
    }

    pub fn colors(&self) -> &[Option<[u8; 3]>] {
        &self.colors
    }

    /// the texels in their slot's colour, when the bytes are a known copy and its slot has one
    pub(crate) fn apply(&self, data: &[u8], format: TextureFormat, width: u32, height: u32, texels: &[[u8; 4]]) -> Option<Arc<[[u8; 4]]>> {
        if self.colors.iter().all(Option::is_none) || self.copies.is_empty() {
            return None;
        }
        let top = data.get(..texture_bytes(format, width, height))?;
        let copy = self.copies.get(&(width, height, format, fingerprint(top)))?;
        let color = (*self.colors.get(copy.slot)?)?;
        Some(texels.iter().zip(copy.mask.iter().chain(std::iter::repeat(&false))).map(|(&texel, &masked)| if masked { tint(texel, color, copy.brightness) } else { texel }).collect())
    }
}

/// the largest size's bytes
fn texture_bytes(format: TextureFormat, width: u32, height: u32) -> usize {
    (width as usize * height as usize * format.bits_per_pixel() as usize).div_ceil(8)
}

fn decode(bytes: &[u8], format: TextureFormat, width: u32, height: u32, levels: u32) -> Vec<[u8; 4]> {
    let levels: Vec<_> = texture_levels(format, width, height, levels).collect();
    let needed = levels.last().map_or(0, |last| last.bytes + (last.width as usize * last.height as usize * format.bits_per_pixel() as usize).div_ceil(8));
    if bytes.len() < needed {
        return Vec::new();
    }
    levels
        .iter()
        .flat_map(|level| {
            let data = &bytes[level.bytes..];
            (0..level.height).flat_map(move |y| (0..level.width).map(move |x| sample_texel(data, format, level.width, x, y)))
        })
        .collect()
}

fn luma([r, g, b, _]: [u8; 4]) -> u32 {
    (77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8
}

/// the colour, as much darker or lighter as the texel is than the copy's average
fn tint(texel: [u8; 4], [r, g, b]: [u8; 3], brightness: u32) -> [u8; 4] {
    let shade = luma(texel) as f32 / brightness as f32;
    let channel = |c: u8| {
        let c = c as f32;
        // past the average, lighter shades head for white rather than clip
        let lit = if shade <= 1.0 { c * shade } else { c + (255.0 - c) * (shade - 1.0).min(1.0) };
        lit.round().clamp(0.0, 255.0) as u8
    };
    [channel(r), channel(g), channel(b), texel[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RGBA8 bytes as the PICA lays them out, the texels' order doesn't matter to these tests
    fn rgba(color: [u8; 4], texels: usize) -> Vec<u8> {
        std::iter::repeat_n([color[3], color[2], color[1], color[0]], texels).flatten().collect()
    }

    /// two copies differing only in one corner: that corner takes the slot's colour, the rest stays
    #[test]
    fn only_where_copies_differ_takes_the_color() {
        let format = TextureFormat::Rgba8;
        let number = 0;
        let (mut green, mut red) = (rgba([200, 180, 150, 255], 64), rgba([200, 180, 150, 255], 64));
        green[..4].copy_from_slice(&[255, 0, 160, 0]);
        red[..4].copy_from_slice(&[255, 0, 0, 160]);
        let mut recolor = Recolor::default();
        recolor.learn(&[&green, &red], number, 8, 8, 1, 0);
        assert_eq!(recolor.known(), 2);

        let texels = decode(&red, format, 8, 8, 1);
        recolor.set_colors(vec![None, None]);
        assert!(recolor.apply(&red, format, 8, 8, &texels).is_none(), "no colour chosen");
        recolor.set_colors(vec![None, Some([0, 0, 200])]);
        let tinted = recolor.apply(&red, format, 8, 8, &texels).expect("a known copy");
        let changed: Vec<usize> = (0..64).filter(|&texel| tinted[texel] != texels[texel]).collect();
        assert_eq!(changed.len(), 1);
        assert_eq!(tinted[changed[0]], [0, 0, 200, 255], "one masked texel is the average, so the colour itself");
        assert!(recolor.apply(&green, format, 8, 8, &decode(&green, format, 8, 8, 1)).is_none(), "the green copy's slot has none");
    }

    #[test]
    fn shading_survives_the_tint() {
        assert_eq!(tint([50, 50, 50, 255], [200, 100, 0], 100), [100, 50, 0, 255]);
        assert_eq!(tint([100, 100, 100, 7], [200, 100, 0], 100), [200, 100, 0, 7]);
        assert_eq!(tint([200, 200, 200, 255], [200, 100, 0], 100), [255, 255, 255, 255]);
    }
}
