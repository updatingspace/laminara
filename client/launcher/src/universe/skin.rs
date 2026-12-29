//! Skin pictures: checks, the old 64 × 32 layout, the header portrait and the
//! two generated outfits used when a real one is missing.

use image::{ImageFormat, ImageReader, Rgba, RgbaImage, imageops};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub const SIDE: u32 = 64;
const LARGEST_FILE: usize = 1 << 20;
const PORTRAIT_SCALE: u32 = 14;
const PORTRAIT_RADIUS: f32 = 28.0;

#[derive(Clone, PartialEq)]
pub struct Skin {
    pub pixels: RgbaImage,
    /// The file used the old layout, which exists only for classic arms.
    pub legacy: bool,
}

pub fn decode(bytes: &[u8]) -> Option<Skin> {
    if bytes.len() > LARGEST_FILE {
        return None;
    }
    let reader = || ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Png);
    let size = reader().into_dimensions().ok()?;
    if size != (SIDE, SIDE) && size != (SIDE, SIDE / 2) {
        return None;
    }
    let picture = reader().decode().ok()?.to_rgba8();
    if picture.height() == SIDE {
        return Some(Skin {
            pixels: picture,
            legacy: false,
        });
    }
    let mut sheet = RgbaImage::new(SIDE, SIDE);
    imageops::replace(&mut sheet, &picture, 0, 0);
    // Old skins share one arm and one leg. Mirror each face into its own slot.
    const FACES: [[u32; 5]; 6] = [
        [4, 0, 4, 0, 4],
        [8, 0, 8, 0, 4],
        [0, 4, 8, 4, 12],
        [4, 4, 4, 4, 12],
        [8, 4, 0, 4, 12],
        [12, 4, 12, 4, 12],
    ];
    for (from, to) in [(0, 16), (40, 32)] {
        for [sx, sy, dx, dy, height] in FACES {
            let face = imageops::crop_imm(&picture, from + sx, 16 + sy, 4, height).to_image();
            let face = imageops::flip_horizontal(&face);
            imageops::replace(&mut sheet, &face, i64::from(to + dx), i64::from(48 + dy));
        }
    }
    // An opaque hat area in an old file means "no hat", as the game reads it.
    let hat = |x: u32, y: u32| (32..64).contains(&x) && y < 16;
    if sheet
        .enumerate_pixels()
        .all(|(x, y, pixel)| !hat(x, y) || pixel.0[3] > 127)
    {
        for y in 0..16 {
            for x in 32..64 {
                sheet.put_pixel(x, y, Rgba([0; 4]));
            }
        }
    }
    Some(Skin {
        pixels: sheet,
        legacy: true,
    })
}

pub fn encode(skin: &Skin) -> Option<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    skin.pixels.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

pub fn over(top: [u8; 4], bottom: [u8; 4]) -> [u8; 4] {
    let (a, b) = (f32::from(top[3]) / 255.0, f32::from(bottom[3]) / 255.0);
    let alpha = a + b * (1.0 - a);
    if alpha <= 0.0 {
        return [0; 4];
    }
    let mix = |index: usize| {
        let sum = f32::from(top[index]) * a + f32::from(bottom[index]) * b * (1.0 - a);
        (sum / alpha).round() as u8
    };
    [mix(0), mix(1), mix(2), (alpha * 255.0).round() as u8]
}

pub fn face(skin: &Skin) -> RgbaImage {
    RgbaImage::from_fn(8, 8, |x, y| {
        let base = skin.pixels.get_pixel(8 + x, 8 + y).0;
        let hat = skin.pixels.get_pixel(40 + x, 8 + y).0;
        Rgba(over(hat, base))
    })
}

/// The 8 × 8 face with crisp pixels and rounded corners.
pub fn portrait(face: &RgbaImage) -> Image {
    let size = 8 * PORTRAIT_SCALE;
    let mut picture = imageops::resize(face, size, size, imageops::FilterType::Nearest);
    crate::media::mask(&mut picture, PORTRAIT_RADIUS);
    to_image(&picture)
}

pub fn to_image(picture: &RgbaImage) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        picture.as_raw(),
        picture.width(),
        picture.height(),
    ))
}

fn hex(color: &str) -> Rgba<u8> {
    let value = u32::from_str_radix(color, 16).expect("a colour literal");
    Rgba([(value >> 16) as u8, (value >> 8) as u8, value as u8, 255])
}

/// A generated outfit. It stands in for a skin that is absent or not loaded.
pub fn stand_in(alternate: bool) -> Skin {
    let pick = |first: &'static str, second: &'static str| if alternate { second } else { first };
    let hair = pick("392938", "4b2f3c");
    let skin = pick("efb68e", "b37556");
    let jacket = pick("167775", "964360");
    let light = pick("4fb6a6", "db7583");
    let (trim, pants, boots) = ("ffcb63", "273749", "482e31");
    let mut sheet = RgbaImage::new(SIDE, SIDE);
    let mut paint = |x: u32, y: u32, w: u32, h: u32, color: &str| {
        let color = hex(color);
        for row in y..y + h {
            for column in x..x + w {
                sheet.put_pixel(column, row, color);
            }
        }
    };
    paint(0, 0, 32, 16, hair);
    for (x, y, w, h) in [
        (8, 10, 8, 6),
        (9, 9, 4, 1),
        (14, 9, 2, 1),
        (6, 12, 2, 3),
        (16, 12, 2, 3),
    ] {
        paint(x, y, w, h, skin);
    }
    for x in [9, 13] {
        paint(x, 12, 2, 1, "faf1de");
    }
    for x in [10, 13] {
        paint(x, 12, 1, 1, "173945");
    }
    paint(11, 14, 2, 1, "aa654d");
    paint(40, 0, 8, 8, jacket);
    paint(32, 8, 32, 1, light);
    paint(32, 9, 32, 1, trim);
    for (x, y, w, h) in [
        (40, 9, 4, 1),
        (40, 10, 1, 2),
        (41, 10, 1, 1),
        (45, 9, 1, 2),
        (47, 10, 2, 2),
        (48, 12, 1, 1),
    ] {
        paint(x, y, w, h, hair);
    }
    paint(46, 8, 1, 1, "fff0bd");
    paint(14, 10, 1, 1, "d39270");
    paint(9, 10, 1, 1, "d39270");
    for x in [34, 50, 56, 60] {
        paint(x, 10, 3, 4, hair);
        paint(x + 1, 14, 2, 1, hair);
    }
    paint(16, 16, 24, 16, jacket);
    paint(20, 20, 8, 12, "f1e4c7");
    paint(20, 20, 8, 1, trim);
    for x in [20, 26] {
        paint(x, 21, 2, 11, jacket);
    }
    paint(22, 22, 6, 1, "c6ac87");
    paint(26, 22, 2, 1, jacket);
    paint(22, 23, 1, 2, "c6ac87");
    paint(20, 29, 8, 2, pick("135958", "71304e"));
    paint(16, 36, 24, 2, trim);
    paint(20, 38, 2, 4, trim);
    paint(20, 38, 1, 3, "da913c");
    paint(22, 38, 1, 2, trim);
    paint(26, 41, 2, 2, light);
    paint(26, 41, 2, 1, "98dfc8");
    paint(34, 39, 4, 4, light);
    paint(35, 38, 2, 6, light);
    paint(35, 40, 2, 2, trim);
    paint(16, 46, 24, 2, boots);
    paint(23, 46, 2, 2, trim);
    for (x, y) in [(40, 16), (32, 48)] {
        paint(x, y, 16, 16, jacket);
        paint(x, y + 5, 16, 1, light);
        paint(x, y + 11, 16, 1, trim);
        paint(x, y + 12, 16, 1, boots);
        paint(x, y + 13, 16, 3, skin);
    }
    for (x, y) in [(40, 32), (48, 48)] {
        paint(x + 4, y, if alternate { 3 } else { 4 }, 4, jacket);
        paint(x, y + 4, 16, 2, light);
        paint(x, y + 10, 16, 1, light);
        paint(x, y + 11, 16, 1, trim);
        paint(x, y + 12, 16, 1, boots);
    }
    for (x, y) in [(0, 16), (16, 48)] {
        paint(x, y, 16, 16, pants);
        paint(x, y + 9, 16, 1, "344b61");
        paint(x, y + 12, 16, 4, boots);
        paint(x, y + 12, 16, 1, "966541");
        paint(x, y + 15, 16, 1, "201e29");
    }
    for y in [32, 48] {
        paint(0, y + 12, 16, 1, "ad7546");
        paint(0, y + 13, 16, 2, boots);
        paint(5, y + 12, 2, 1, trim);
    }
    Skin {
        pixels: sheet,
        legacy: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let picture = RgbaImage::from_fn(width, height, |x, y| Rgba(paint(x, y)));
        let mut out = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn only_skin_sized_png_files_are_read() {
        assert!(!decode(&png(64, 64, |_, _| [1; 4])).unwrap().legacy);
        assert!(decode(&png(64, 32, |_, _| [1; 4])).unwrap().legacy);
        assert!(decode(&png(128, 128, |_, _| [1; 4])).is_none());
        assert!(decode(&vec![0; LARGEST_FILE + 1]).is_none());
        assert!(decode(b"\x89PNG\r\n\x1a\nbroken").is_none());
    }

    #[test]
    fn an_old_skin_gets_mirrored_limbs() {
        let old = decode(&png(64, 32, |x, y| [x as u8, y as u8, 0, 255])).unwrap();
        // The front of the arm: column 44 mirrors into column 39.
        assert_eq!(old.pixels.get_pixel(39, 52).0, [44, 20, 0, 255]);
        // The outer leg side moves to the opposite side.
        assert_eq!(old.pixels.get_pixel(27, 52).0, [0, 20, 0, 255]);
        assert_eq!(old.pixels.get_pixel(40, 8).0[3], 0, "opaque hat is dropped");
    }

    #[test]
    fn saving_keeps_every_pixel() {
        let skin = stand_in(true);
        assert!(decode(&encode(&skin).unwrap()).unwrap() == skin);
    }
}
