//! textures drawn in colours of the player's choosing
//! a title that keeps one picture in several colours (a tunic in green, blue and red, say) gives each copy a slot,
//! the texels where the copies differ take the slot's colour, keeping their shading, the rest stay as they are

use std::collections::HashMap;
use std::sync::Arc;

use crate::raster::{fingerprint, texture_levels, Level};
use crate::texture::{decode_texture, TextureFormat};

/// copies closer than this in every channel count as the same, ETC1 blocks shift a little between them
const SAME: u8 = 24;
/// the least a channel counts for when it lightens, so even black keeps a sheen on its highlights
const DARKEST: f32 = 40.0;

/// a triangle in texture coordinates, 0 to 1 across, 0 at the bottom to 1 at the top
pub type Triangle = [[f32; 2]; 3];

/// how a picture lies in memory: the PICA's format number for it, its size and how many sizes follow it
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub levels: u32,
}

/// one copy of a picture
#[derive(Clone)]
struct Variant {
    /// one per texel of every size, the part it's in, none where the picture shows as it is
    parts: Vec<Option<u8>>,
    shades: Vec<Shade>,
}

/// a part's slot, and how bright its texels of the largest size are on average, 1 to 255
#[derive(Clone, Copy)]
struct Shade {
    slot: usize,
    brightness: u32,
}

/// the copies known, by size, format and the hash of the largest size's bytes, and each slot's colour
#[derive(Clone, Default)]
pub struct Recolor {
    copies: Arc<HashMap<(u32, u32, TextureFormat, u64), Variant>>,
    colors: Vec<Option<[u8; 3]>>,
}

impl Recolor {
    /// learns a picture from its copies' bytes as memory will hold them, every size,
    /// the first copy taking slot first, the next first + 1 and so on,
    /// the texels under the triangles apart are shaded on their own, so a brighter piece (hair, say) keeps its look next to the rest
    pub fn learn(&mut self, copies: &[&[u8]], shape: Shape, first: usize, apart: &[Triangle]) {
        let Shape { width, height, levels, .. } = shape;
        let format = TextureFormat::from_raw(shape.format);
        let decoded: Vec<Vec<[u8; 4]>> = copies.iter().map(|bytes| decode(bytes, format, width, height, levels)).collect();
        let Some(texels) = decoded.first().map(Vec::len).filter(|&count| count > 0 && decoded.iter().all(|copy| copy.len() == count)) else {
            return;
        };
        let under = covered(apart, texture_levels(format, width, height, levels), texels);
        let parts: Vec<Option<u8>> = (0..texels).map(|texel| differs(&decoded, texel, texel).then_some(under[texel] as u8)).collect();
        let top = (width * height) as usize;
        let known = Arc::make_mut(&mut self.copies);
        for (index, (bytes, texels)) in copies.iter().zip(&decoded).enumerate() {
            let shades = (0..2).map(|part| Shade { slot: first + index, brightness: brightness(&texels[..top], &parts[..top], part) }).collect();
            let key = (width, height, format, fingerprint(&bytes[..texture_bytes(format, width, height)]));
            known.insert(key, Variant { parts: parts.clone(), shades });
        }
    }

    /// learns a picture holding count copies one after another in memory, rows rows each, the first copy taking slot first and so on
    pub fn learn_strip(&mut self, bytes: &[u8], shape: Shape, rows: u32, count: usize, first: usize) {
        let Shape { width, height, .. } = shape;
        let format = TextureFormat::from_raw(shape.format);
        let texels = decode(bytes, format, width, height, 1);
        let band = (width * rows) as usize;
        if texels.is_empty() || band * count > texels.len() {
            return;
        }
        let bands: Vec<Vec<[u8; 4]>> = texels.chunks(band).take(count).map(<[_]>::to_vec).collect();
        let parts: Vec<Option<u8>> = (0..texels.len()).map(|texel| (texel < band * count && differs(&bands, texel % band, texel % band)).then_some((texel / band) as u8)).collect();
        let shades = (0..count).map(|part| Shade { slot: first + part, brightness: brightness(&texels, &parts, part) }).collect();
        let key = (width, height, format, fingerprint(&bytes[..texture_bytes(format, width, height)]));
        Arc::make_mut(&mut self.copies).insert(key, Variant { parts, shades });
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

    /// the texels in their slot's colour, when the bytes are a known copy and a slot of it has one
    pub(crate) fn apply(&self, data: &[u8], format: TextureFormat, width: u32, height: u32, texels: &[[u8; 4]]) -> Option<Arc<[[u8; 4]]>> {
        if self.colors.iter().all(Option::is_none) || self.copies.is_empty() {
            return None;
        }
        let top = data.get(..texture_bytes(format, width, height))?;
        let copy = self.copies.get(&(width, height, format, fingerprint(top)))?;
        let colors: Vec<Option<([u8; 3], u32)>> = copy.shades.iter().map(|shade| Some(((*self.colors.get(shade.slot)?)?, shade.brightness))).collect();
        if colors.iter().all(Option::is_none) {
            return None;
        }
        let parts = copy.parts.iter().chain(std::iter::repeat(&None));
        Some(texels.iter().zip(parts).map(|(&texel, part)| match part.and_then(|part| colors[part as usize]) {
            Some((color, brightness)) => tint(texel, color, brightness),
            None => texel,
        }).collect())
    }
}

/// whether any copy's texel at at differs from the first's at from
fn differs(copies: &[Vec<[u8; 4]>], from: usize, at: usize) -> bool {
    copies.iter().any(|copy| copy[at].iter().zip(&copies[0][from]).take(3).any(|(a, b)| a.abs_diff(*b) > SAME))
}

/// how bright a part's texels are on average
fn brightness(texels: &[[u8; 4]], parts: &[Option<u8>], part: usize) -> u32 {
    let shown: Vec<u32> = texels.iter().zip(parts).filter(|(_, &of)| of == Some(part as u8)).map(|(texel, _)| luma(*texel)).collect();
    (shown.iter().sum::<u32>() / shown.len().max(1) as u32).max(1)
}

/// one per texel of every size, true where a triangle covers it, the texture repeating past its edges
fn covered(triangles: &[Triangle], levels: impl Iterator<Item = Level>, texels: usize) -> Vec<bool> {
    let mut under = vec![false; texels];
    for level in levels {
        let (width, height) = (level.width as f32, level.height as f32);
        for triangle in triangles {
            let corners = triangle.map(|[u, v]| [u * width, (1.0 - v) * height]);
            let (left, right) = (corners.iter().map(|c| c[0]).fold(f32::MAX, f32::min), corners.iter().map(|c| c[0]).fold(f32::MIN, f32::max));
            let (low, high) = (corners.iter().map(|c| c[1]).fold(f32::MAX, f32::min), corners.iter().map(|c| c[1]).fold(f32::MIN, f32::max));
            if !(right - left).is_finite() || right - left > width * 4.0 || high - low > height * 4.0 {
                continue;
            }
            for y in (low.floor() as i64 - 1)..=(high.ceil() as i64) {
                for x in (left.floor() as i64 - 1)..=(right.ceil() as i64) {
                    if inside(&corners, [x as f32 + 0.5, y as f32 + 0.5]) {
                        let (x, y) = (x.rem_euclid(level.width as i64) as usize, y.rem_euclid(level.height as i64) as usize);
                        if let Some(texel) = under.get_mut(level.texels + y * level.width as usize + x) {
                            *texel = true;
                        }
                    }
                }
            }
        }
    }
    under
}

/// whether a texel's centre lies within half a texel of the triangle, so filtering at its edges stays in the part
fn inside(corners: &[[f32; 2]; 3], [x, y]: [f32; 2]) -> bool {
    let area = (corners[1][0] - corners[0][0]) * (corners[2][1] - corners[0][1]) - (corners[1][1] - corners[0][1]) * (corners[2][0] - corners[0][0]);
    if area == 0.0 {
        return false;
    }
    (0..3).all(|edge| {
        let ([ax, ay], [bx, by]) = (corners[edge], corners[(edge + 1) % 3]);
        let length = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt().max(f32::EPSILON);
        ((bx - ax) * (y - ay) - (by - ay) * (x - ax)) * area.signum() / length >= -0.5
    })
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
    let mut texels = Vec::new();
    for level in levels {
        decode_texture(&bytes[level.bytes..], format, level.width, level.height, &mut texels);
    }
    texels
}

fn luma([r, g, b, _]: [u8; 4]) -> u32 {
    (77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8
}

/// the colour, as much darker or lighter as the texel is than the copy's average
fn tint(texel: [u8; 4], [r, g, b]: [u8; 3], brightness: u32) -> [u8; 4] {
    let shade = luma(texel) as f32 / brightness as f32;
    let channel = |c: u8| {
        let c = c as f32;
        // past the average, lighter shades head for white rather than clip, but no faster than the colour itself grows,
        // so a dark colour stays dark instead of washing out
        let lit = if shade <= 1.0 { c * shade } else { (c + (255.0 - c) * (shade - 1.0).min(1.0)).min(c.max(DARKEST) * shade) };
        lit.round().clamp(0.0, 255.0) as u8
    };
    [channel(r), channel(g), channel(b), texel[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA8: Shape = Shape { format: 0, width: 8, height: 8, levels: 1 };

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
        recolor.learn(&[&green, &red], Shape { format: number, width: 8, height: 8, levels: 1 }, 0, &[]);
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

    /// a bright piece and a dark one in different colours: each takes the colour itself at its own average
    #[test]
    fn a_piece_apart_is_shaded_on_its_own() {
        let format = TextureFormat::Rgba8;
        let (mut green, mut red) = (rgba([100, 100, 100, 255], 64), rgba([100, 100, 100, 255], 64));
        // texel 0 dark, texel 1 bright, in each copy's own colour
        green[..8].copy_from_slice(&[255, 0, 40, 0, 255, 0, 240, 0]);
        red[..8].copy_from_slice(&[255, 0, 0, 40, 255, 0, 0, 240]);
        let texels = decode(&red, format, 8, 8, 1);
        let bright = (0..64).find(|&texel| texels[texel][0] == 240).unwrap();
        let (x, y) = ((bright % 8) as f32, (bright / 8) as f32);
        // a small triangle around the bright texel's centre, v counting up from the bottom
        let around: Triangle = [[(x + 0.3) / 8.0, 1.0 - (y + 0.3) / 8.0], [(x + 0.8) / 8.0, 1.0 - (y + 0.3) / 8.0], [(x + 0.5) / 8.0, 1.0 - (y + 0.8) / 8.0]];
        let mut recolor = Recolor::default();
        recolor.learn(&[&green, &red], RGBA8, 0, &[around]);
        recolor.set_colors(vec![None, Some([0, 0, 200])]);
        let tinted = recolor.apply(&red, format, 8, 8, &texels).expect("a known copy");
        assert_eq!(tinted[bright], [0, 0, 200, 255], "the bright piece at its own average");
        let dark = (0..64).find(|&texel| texels[texel][0] == 40).unwrap();
        assert_eq!(tinted[dark], [0, 0, 200, 255], "and the dark rest at its");

        let mut together = Recolor::default();
        together.learn(&[&green, &red], RGBA8, 0, &[]);
        together.set_colors(vec![None, Some([0, 0, 200])]);
        let washed = together.apply(&red, format, 8, 8, &texels).unwrap()[bright];
        assert_ne!(washed, [0, 0, 200, 255], "shaded together it drifts off the colour");
    }

    /// a strip of three copies, each band takes its own slot's colour
    #[test]
    fn a_strip_gives_each_band_its_slot() {
        let format = TextureFormat::Rgba8;
        let mut strip = rgba([100, 100, 100, 255], 8 * 24);
        for (band, color) in [[0, 160, 0], [0, 0, 160], [160, 0, 0]].iter().enumerate() {
            // the texels of each band's first row, wherever they lie in memory
            let texels = decode(&strip, format, 8, 24, 1);
            let first = (0..texels.len()).find(|&texel| texel / 64 == band && texel % 8 == 0 && texels[texel] == [100, 100, 100, 255]).unwrap();
            let at = (0..8 * 24).find(|&index| { let mut probe = strip.clone(); probe[index * 4..index * 4 + 4].copy_from_slice(&[255, 1, 2, 3]); decode(&probe, format, 8, 24, 1)[first] == [3, 2, 1, 255] }).unwrap();
            strip[at * 4..at * 4 + 4].copy_from_slice(&[255, color[2], color[1], color[0]]);
        }
        let texels = decode(&strip, format, 8, 24, 1);
        let mut recolor = Recolor::default();
        recolor.learn_strip(&strip, Shape { height: 24, ..RGBA8 }, 8, 3, 0);
        recolor.set_colors(vec![Some([9, 9, 9]), None, Some([200, 0, 200])]);
        let tinted = recolor.apply(&strip, format, 8, 24, &texels).expect("a known strip");
        let changed: Vec<usize> = (0..texels.len()).filter(|&texel| tinted[texel] != texels[texel]).collect();
        assert_eq!(changed.len(), 2, "the blue band has no colour");
        assert_eq!(changed.iter().map(|texel| texel / 64).collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(tinted[changed[1]], [200, 0, 200, 255]);
    }

    #[test]
    fn shading_survives_the_tint() {
        assert_eq!(tint([50, 50, 50, 255], [200, 100, 0], 100), [100, 50, 0, 255]);
        assert_eq!(tint([100, 100, 100, 7], [200, 100, 0], 100), [200, 100, 0, 7]);
        assert_eq!(tint([200, 200, 200, 255], [200, 100, 0], 100), [255, 200, 80, 255]);
    }

    /// a highlight on a dark colour stays near it, where heading for white would wash it out
    #[test]
    fn a_dark_colour_stays_dark() {
        assert_eq!(tint([150, 150, 150, 255], [32, 16, 48], 100), [60, 60, 72, 255]);
        assert_eq!(tint([150, 150, 150, 255], [0, 0, 0], 100), [60, 60, 60, 255]);
        assert_eq!(tint([150, 150, 150, 255], [200, 200, 200], 100), [228, 228, 228, 255], "light colours as before");
    }
}
