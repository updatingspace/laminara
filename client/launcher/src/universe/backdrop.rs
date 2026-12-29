//! Full-window pictures: the photo with its shade, drawn once per size. The
//! software renderer then only copies an opaque image.

use image::{Rgb, RgbImage, imageops};
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

use super::album::{Photo, Tone};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
}

type Colour = [f32; 3];

pub fn shade(tone: Tone) -> [u8; 3] {
    match tone {
        Tone::Rose => [0x1d, 0x13, 0x25],
        Tone::Clay => [0x21, 0x18, 0x18],
        Tone::Pine => [0x0a, 0x1a, 0x1b],
        Tone::Sky => [0x11, 0x1c, 0x35],
        Tone::Night => [0x0b, 0x11, 0x1a],
    }
}

/// `at`, colour and alpha. Colours blend premultiplied, as in the mock-up.
type Stop = (f32, [u8; 3], f32);

fn gradient(stops: &[Stop], at: f32) -> (Colour, f32) {
    let premultiplied = |stop: &Stop| (stop.1.map(|value| f32::from(value) * stop.2), stop.2);
    let after = stops.iter().position(|stop| stop.0 >= at);
    match after {
        Some(0) => premultiplied(&stops[0]),
        None => premultiplied(&stops[stops.len() - 1]),
        Some(next) => {
            let (left, right) = (&stops[next - 1], &stops[next]);
            let mix = (at - left.0) / (right.0 - left.0).max(f32::EPSILON);
            let ((a, alpha), (b, beta)) = (premultiplied(left), premultiplied(right));
            (
                [0, 1, 2].map(|index| a[index] + (b[index] - a[index]) * mix),
                alpha + (beta - alpha) * mix,
            )
        }
    }
}

/// Precomputed along one axis: gradients here are only horizontal or vertical.
fn ramp(stops: &[Stop], length: u32) -> Vec<(Colour, f32)> {
    (0..length)
        .map(|index| gradient(stops, (index as f32 + 0.5) / length as f32))
        .collect()
}

fn cover(photo: &RgbImage, area: [f32; 4], focus: [f32; 2], canvas: (u32, u32)) -> (RgbImage, i64) {
    let [left, top, width, height] = area;
    let (from_width, from_height) = (photo.width() as f32, photo.height() as f32);
    let zoom = (width / from_width).max(height / from_height);
    let (crop_width, crop_height) = (width / zoom, height / zoom);
    let crop_left = (from_width - crop_width) * focus[0];
    let crop_top = (from_height - crop_height) * focus[1];
    // Sample the source at each target pixel centre, clamped at its edges.
    let first = left.max(0.0).floor() as u32;
    let last = (left + width).min(canvas.0 as f32).ceil() as u32;
    let columns: Vec<_> = (first..last)
        .map(|x| weights(crop_left + (x as f32 + 0.5 - left) / zoom, photo.width()))
        .collect();
    let rows: Vec<_> = (0..canvas.1)
        .map(|y| weights(crop_top + (y as f32 + 0.5 - top) / zoom, photo.height()))
        .collect();
    let source = photo.as_raw();
    let stride = photo.width() as usize * 3;
    // Horizontal pass over the source rows, then a vertical one.
    let wide = columns.len() * 3;
    let mut middle = vec![0f32; wide * photo.height() as usize];
    for (y, line) in middle.chunks_exact_mut(wide.max(1)).enumerate() {
        let line_source = &source[y * stride..(y + 1) * stride];
        for (column, pixel) in columns.iter().zip(line.chunks_exact_mut(3)) {
            for &(at, weight) in column {
                for (channel, value) in pixel.iter_mut().enumerate() {
                    *value += f32::from(line_source[at * 3 + channel]) * weight;
                }
            }
        }
    }
    let mut out = RgbImage::new(columns.len() as u32, canvas.1);
    for (row, line) in rows.iter().zip(
        out.as_flat_samples_mut()
            .samples
            .chunks_exact_mut(wide.max(1)),
    ) {
        let part = |index: usize| {
            let (at, weight) = row[index];
            (&middle[at * wide..(at + 1) * wide], weight)
        };
        let parts = [part(0), part(1), part(2), part(3)];
        for (index, value) in line.iter_mut().enumerate() {
            let sum: f32 = parts
                .iter()
                .map(|(line, weight)| line[index] * weight)
                .sum();
            *value = sum.round().clamp(0.0, 255.0) as u8;
        }
    }
    (out, i64::from(first))
}

/// Catmull-Rom weights of the four neighbours.
fn weights(center: f32, length: u32) -> [(usize, f32); 4] {
    let base = (center - 0.5).floor();
    let t = center - 0.5 - base;
    let at = |offset: f32| (base + offset).clamp(0.0, length as f32 - 1.0) as usize;
    [
        (at(-1.0), ((-0.5 * t + 1.0) * t - 0.5) * t),
        (at(0.0), (1.5 * t - 2.5) * t * t + 1.0),
        (at(1.0), ((-1.5 * t + 2.0) * t + 0.5) * t),
        (at(2.0), (0.5 * t - 0.5) * t * t),
    ]
}

fn decode(photo: &Photo) -> Option<RgbImage> {
    let picture = image::load_from_memory(&photo.bytes).ok()?.to_rgb8();
    let longest = picture.width().max(picture.height());
    if longest <= 2048 {
        return Some(picture);
    }
    let fit = |side: u32| (side * 2048 / longest).max(1);
    Some(imageops::thumbnail(
        &picture,
        fit(picture.width()),
        fit(picture.height()),
    ))
}

fn blend(under: Colour, (over, alpha): (Colour, f32)) -> Colour {
    [0, 1, 2].map(|index| over[index] + under[index] * (1.0 - alpha))
}

fn canvas(size: Size) -> (u32, u32) {
    let side = |logical: f32| ((logical * size.scale).round() as u32).clamp(1, 8192);
    (side(size.width), side(size.height))
}

fn paint(
    (width, height): (u32, u32),
    colour: impl Fn(u32, u32) -> Colour,
) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut out = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
    for (y, line) in out
        .make_mut_slice()
        .chunks_exact_mut(width as usize)
        .enumerate()
    {
        for (x, pixel) in line.iter_mut().enumerate() {
            // Ordered dither: dark gradients would otherwise show bands.
            const DITHER: [[f32; 4]; 4] = [
                [0.03, 0.53, 0.16, 0.66],
                [0.78, 0.28, 0.91, 0.41],
                [0.22, 0.72, 0.09, 0.59],
                [0.97, 0.47, 0.84, 0.34],
            ];
            let [r, g, b] = colour(x as u32, y as u32)
                .map(|value| (value + DITHER[y % 4][x % 4]).clamp(0.0, 255.0) as u8);
            *pixel = Rgb8Pixel { r, g, b };
        }
    }
    out
}

/// The home photo with its tone, or the shade alone when there is no photo.
pub fn home(photo: Option<&Photo>, tone: Tone, size: Size) -> SharedPixelBuffer<Rgb8Pixel> {
    let (width, height) = canvas(size);
    let shade_colour = shade(tone);
    let base = shade_colour.map(f32::from);
    let across = ramp(
        &[
            (0.02, shade_colour, 1.0),
            (0.25, shade_colour, 0.89),
            (0.68, shade_colour, 0.0),
        ],
        width,
    );
    let down = ramp(
        &[
            (0.0, [0x0a, 0x08, 0x12], 0.588),
            (0.28, [0; 3], 0.0),
            (0.65, [0; 3], 0.0),
            (1.0, [0x0a, 0x0a, 0x13], 0.788),
        ],
        height,
    );
    let placed = photo.and_then(|photo| {
        let picture = decode(photo)?;
        let share = match tone {
            Tone::Night => 0.64 * size.width,
            Tone::Sky => 0.66 * size.width,
            _ => (0.73 * size.width).max(size.height.min(0.9 * size.width)),
        } * size.scale;
        let focus = match tone {
            Tone::Night => [0.44, 0.5],
            Tone::Sky => [0.40, 0.14],
            Tone::Pine => [0.5, 0.28],
            _ => [0.5, 0.5],
        };
        let left = width as f32 - share;
        let brightness = if photo.entry.icon == "hall" {
            1.37
        } else {
            1.0
        };
        let (picture, first) = cover(
            &picture,
            [left, 0.0, share, height as f32],
            focus,
            (width, height),
        );
        Some((picture, first, left, share, brightness))
    });
    paint((width, height), |x, y| {
        let mut colour = base;
        if let Some((picture, first, left, share, brightness)) = &placed
            && i64::from(x) >= *first
        {
            let Rgb(pixel) = *picture.get_pixel((i64::from(x) - first) as u32, y);
            let visible = ((x as f32 + 0.5 - left) / (share * 0.29)).clamp(0.0, 1.0);
            for (value, channel) in colour.iter_mut().zip(pixel) {
                let bright = (f32::from(channel) * brightness).min(255.0);
                *value += (bright - *value) * visible;
            }
        }
        blend(blend(colour, down[y as usize]), across[x as usize])
    })
}

pub fn welcome(photo: Option<&Photo>, size: Size) -> SharedPixelBuffer<Rgb8Pixel> {
    let (width, height) = canvas(size);
    let across = ramp(
        &[
            (0.0, [0x18, 0x11, 0x23], 1.0),
            (0.29, [0x18, 0x11, 0x23], 0.961),
            (0.49, [0x1b, 0x14, 0x22], 0.549),
            (0.72, [0; 3], 0.0),
        ],
        width,
    );
    let down = ramp(
        &[
            (0.0, [0x10, 0x0e, 0x1a], 0.38),
            (0.25, [0; 3], 0.0),
            (0.70, [0; 3], 0.0),
            (1.0, [0x10, 0x0d, 0x19], 1.0),
        ],
        height,
    );
    let placed = photo.and_then(decode).map(|picture| {
        let side = 0.82 * width as f32;
        let high = side * picture.height() as f32 / picture.width() as f32;
        let (left, top) = (0.32 * width as f32, (height as f32 - high) / 2.0);
        let (picture, first) = cover(
            &picture,
            [left, top, side, high],
            [0.5, 0.5],
            (width, height),
        );
        (picture, first, top, top + high)
    });
    paint((width, height), |x, y| {
        let mut colour = [11.0, 11.0, 13.0];
        if let Some((picture, first, top, bottom)) = &placed
            && i64::from(x) >= *first
            && (*top..*bottom).contains(&(y as f32 + 0.5))
        {
            colour = picture
                .get_pixel((i64::from(x) - first) as u32, y)
                .0
                .map(f32::from);
        }
        blend(blend(colour, down[y as usize]), across[x as usize])
    })
}

/// The violet glow behind the character and the shadow on the ground.
pub fn stage(size: Size, model_height: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (width, height) = canvas(size);
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let ellipse = |x: f32, y: f32, center: [f32; 2], radius: [f32; 2]| {
        let (dx, dy) = ((x - center[0]) / radius[0], (y - center[1]) / radius[1]);
        (1.0 - (dx * dx + dy * dy).sqrt()).max(0.0)
    };
    let reach = std::f32::consts::SQRT_2;
    let glow = [
        size.width / 2.0 * reach * 0.71,
        size.height / 2.0 * reach * 0.71,
    ];
    let ground = [
        size.width * 0.27 * reach * 0.7,
        model_height * 0.045 * reach * 0.7,
    ];
    let floor = [size.width / 2.0, model_height * (0.88 + 0.045)];
    for (index, pixel) in out.make_mut_slice().iter_mut().enumerate() {
        let x = (index as u32 % width) as f32 / size.scale;
        let y = (index as u32 / width) as f32 / size.scale;
        let light = ellipse(x, y, [size.width / 2.0, size.height / 2.0], glow);
        let dark = ellipse(x, y, floor, ground) * 0.667;
        let shine = [0x3b, 0x2e, 0x4a].map(|value| value as f32 * light * (1.0 - dark));
        let alpha = light + dark * (1.0 - light);
        *pixel = Rgba8Pixel::new(
            shine[0] as u8,
            shine[1] as u8,
            shine[2] as u8,
            (alpha * 255.0) as u8,
        );
    }
    out
}

/// A soft panel shadow, stretched around its middle by the interface.
pub const SHADOW_EDGE: u16 = 64;

pub fn shadow() -> slint::Image {
    const SIDE: u32 = SHADOW_EDGE as u32 * 2 + 8;
    let inset = 34;
    let mut mask = image::GrayImage::new(SIDE, SIDE);
    for y in inset..SIDE - inset {
        for x in inset..SIDE - inset {
            mask.put_pixel(x, y, image::Luma([255]));
        }
    }
    let soft = imageops::blur(&mask, 14.0);
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(SIDE, SIDE);
    for (pixel, value) in out.make_mut_slice().iter_mut().zip(soft.pixels()) {
        *pixel = Rgba8Pixel::new(0, 0, 0, (f32::from(value.0[0]) * 0.36) as u8);
    }
    let mut image = slint::Image::from_rgba8_premultiplied(out);
    image.set_nine_slice_edges(SHADOW_EDGE, SHADOW_EDGE, SHADOW_EDGE, SHADOW_EDGE);
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::universe::album::Album;

    #[test]
    fn text_side_stays_shaded_and_the_photo_shows_on_the_right() {
        let album = Album::embedded();
        let size = Size {
            width: 1180.0,
            height: 720.0,
            scale: 1.0,
        };
        for photo in &album.photos {
            let tone = photo.entry.tone();
            let picture = home(Some(photo), tone, size);
            let pixel = |x: usize, y: usize| picture.as_slice()[y * 1180 + x];
            let left = pixel(5, 300);
            for (value, wanted) in [left.r, left.g, left.b].iter().zip(shade(tone)) {
                assert!(value.abs_diff(wanted) <= 2, "{}", photo.entry.file);
            }
            let bright = (200..560)
                .flat_map(|y| (600..1180).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let pixel = pixel(x, y);
                    u32::from(pixel.r) + u32::from(pixel.g) + u32::from(pixel.b)
                })
                .max();
            assert!(bright > Some(120), "{}", photo.entry.file);
        }
    }

    #[test]
    fn odd_sizes_do_not_panic() {
        let album = Album::embedded();
        for (width, height) in [(810.0, 620.0), (1.0, 1.0), (300.0, 1400.0), (2560.0, 700.0)] {
            let size = Size {
                width,
                height,
                scale: 1.25,
            };
            for photo in album.photos.iter().map(Some).chain([None]) {
                home(photo, Tone::Night, size);
                welcome(photo, size);
            }
        }
    }
}
