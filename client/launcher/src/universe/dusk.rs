//! The twilight scene of the start window: a forest, a hut and a river drawn on
//! a grid of 196 × 196. The numbers and their order repeat the approved sketch,
//! `design/Updating-Universe-Preloader-v1/preloader.html`.

use slint::{Rgb8Pixel, SharedPixelBuffer};

pub const SIDE: usize = 196;
/// One round of the mark, seconds.
pub const RHYTHM: f64 = 3.8;

type Colour = [f64; 4];

const fn rgb(value: u32) -> Colour {
    rgba((value << 8) | 0xff)
}

const fn rgba(value: u32) -> Colour {
    [
        ((value >> 24) & 0xff) as f64,
        ((value >> 16) & 0xff) as f64,
        ((value >> 8) & 0xff) as f64,
        (value & 0xff) as f64 / 255.0,
    ]
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 = self.0 * 16807 % 2_147_483_647;
        self.0 as f64 / 2_147_483_647.0
    }
}

struct Canvas(Vec<Rgb8Pixel>);

impl Canvas {
    fn blend(&mut self, x: i64, y: i64, colour: Colour) {
        if (0..SIDE as i64).contains(&x) && (0..SIDE as i64).contains(&y) {
            let pixel = &mut self.0[y as usize * SIDE + x as usize];
            let mix =
                |old: u8, new: f64| (f64::from(old) * (1.0 - colour[3]) + new * colour[3]).round();
            *pixel = Rgb8Pixel::new(
                mix(pixel.r, colour[0]) as u8,
                mix(pixel.g, colour[1]) as u8,
                mix(pixel.b, colour[2]) as u8,
            );
        }
    }

    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, colour: Colour) {
        let (left, top) = (x.floor() as i64, y.floor() as i64);
        for row in top..top + h.ceil() as i64 {
            for column in left..left + w.ceil() as i64 {
                self.blend(column, row, colour);
            }
        }
    }

    fn fade(&mut self, from: f64, to: f64, stops: &[(f64, Colour)]) {
        for row in from as i64..to as i64 {
            let place = (row as f64 + 0.5 - from) / (to - from);
            let next = stops
                .iter()
                .position(|stop| stop.0 > place)
                .unwrap_or(stops.len() - 1)
                .max(1);
            let ((a, first), (b, second)) = (stops[next - 1], stops[next]);
            let share = ((place - a) / (b - a)).clamp(0.0, 1.0);
            let colour = std::array::from_fn(|i| first[i] + (second[i] - first[i]) * share);
            for column in 0..SIDE as i64 {
                self.blend(column, row, colour);
            }
        }
    }

    fn fir(&mut self, x: f64, y: f64, h: f64, colour: Colour) {
        self.rect(x - 1.0, y - h, 2.0, h, colour);
        for tier in 0..4 {
            let tier = f64::from(tier);
            let top = y - h + (tier * h * 0.17).floor();
            let width = h * (0.075 + tier * 0.027);
            for step in 0..5 {
                let step = f64::from(step);
                let half = ((step + 1.0) * width / 5.0).floor();
                let tall = (h * 0.05).ceil();
                self.rect(
                    x - half,
                    top + step * tall,
                    half * 2.0 + 1.0,
                    tall + 1.0,
                    colour,
                );
            }
        }
    }

    fn ridge(&mut self, random: &mut Random, points: &[(f64, f64)], colour: Colour, trees: f64) {
        for pair in points.windows(2) {
            let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
            let mut x = x0;
            while x < x1 {
                let y = (y0 + (y1 - y0) * (x - x0) / (x1 - x0) + random.next() * 1.7 + 0.5).floor();
                self.rect(x, y, 2.0, 114.0 - y, colour);
                if trees > 0.0 && random.next() < 0.7 {
                    let tall = 3.0 + (random.next() * trees).floor();
                    self.fir(x, y + 1.0, tall, colour);
                }
                x += 2.0;
            }
        }
    }
}

struct Star {
    x: f64,
    y: f64,
    phase: f64,
}

pub struct Scene {
    still: Vec<Rgb8Pixel>,
    stars: Vec<Star>,
}

impl Default for Scene {
    fn default() -> Self {
        Self::new()
    }
}

impl Scene {
    pub fn new() -> Self {
        let mut c = Canvas(vec![Rgb8Pixel::new(0x11, 0x14, 0x1b); SIDE * SIDE]);
        let mut random = Random(127);
        let r = &mut random;
        let mut stars = Vec::new();
        c.fade(
            0.0,
            113.0,
            &[
                (0.0, rgb(0x10152c)),
                (0.37, rgb(0x262850)),
                (0.66, rgb(0x514579)),
                (0.82, rgb(0xc27889)),
                (0.94, rgb(0xffb578)),
                (1.0, rgb(0xffdb98)),
            ],
        );
        for _ in 0..112 {
            let x = (r.next() * 196.0).floor();
            let y = (r.next() * 85.0).floor();
            // The mark and the name stand here.
            if (x - 98.0).abs() < (if y < 54.0 { 26.0 } else { 44.0 }) && y > 13.0 {
                continue;
            }
            let phase = r.next() * 7.0;
            stars.push(Star { x, y, phase });
        }
        for _ in 0..24 {
            let x = r.next() * 196.0;
            let y = 68.0 + r.next() * 31.0;
            if y < 85.0 && (x - 98.0).abs() < 58.0 {
                continue;
            }
            let long = r.next() * 25.0 + 6.0;
            c.rect(x - 12.0, y, long, 1.0, rgba(0xffc3_9b55));
            let short = r.next() * 12.0 + 3.0;
            c.rect(x - 6.0, y - 2.0, short, 2.0, rgba(0xfdb5_a733));
        }
        let far = [
            (0.0, 79.0),
            (28.0, 92.0),
            (42.0, 85.0),
            (62.0, 99.0),
            (76.0, 94.0),
            (98.0, 105.0),
            (112.0, 99.0),
            (120.0, 101.0),
            (146.0, 83.0),
            (154.0, 89.0),
            (174.0, 75.0),
            (196.0, 86.0),
        ];
        c.ridge(r, &far, rgb(0x80547a), 0.0);
        let middle = [
            (0.0, 79.0),
            (32.0, 99.0),
            (50.0, 96.0),
            (84.0, 107.0),
            (104.0, 110.0),
            (132.0, 100.0),
            (146.0, 101.0),
            (184.0, 87.0),
            (196.0, 90.0),
        ];
        c.ridge(r, &middle, rgb(0x473c65), 4.0);
        let near = [
            (0.0, 87.0),
            (32.0, 100.0),
            (54.0, 107.0),
            (76.0, 109.0),
            (96.0, 112.0),
            (128.0, 109.0),
            (166.0, 95.0),
            (196.0, 94.0),
        ];
        c.ridge(r, &near, rgb(0x282749), 5.0);
        c.fade(
            113.0,
            148.0,
            &[
                (0.0, rgb(0xc77d87)),
                (0.28, rgb(0x70567a)),
                (0.67, rgb(0x383651)),
                (1.0, rgb(0x11141b)),
            ],
        );
        for k in 0..110 {
            let y = 113.0 + r.next() * 27.0;
            let x = r.next() * 170.0 + 6.0;
            let w = r.next() * 14.0 + 1.0;
            let tone = if k % 2 == 1 { 0x2927_4f66 } else { 0xfba7_9455 };
            c.rect(x, y, w, 1.0, rgba(tone));
            if k < 20 {
                let x = 90.0 + r.next() * 18.0;
                let w = r.next() * 7.0 + 1.0;
                c.rect(x, y, w, 1.0, rgba(0xffcb_8c9c));
            }
        }
        for x in (0..196).step_by(2).map(f64::from) {
            let off = (x - 98.0).abs();
            let y = 117.0 + (off - 37.0) * 0.18 + r.next() * 2.0;
            if off > 30.0 {
                c.rect(x, 111.0, 2.0, (y - 111.0).max(1.0), rgb(0x1d203b));
            }
            if off > 45.0 {
                c.rect(x, 117.0 + r.next() * 6.0, 2.0, 28.0, rgb(0x171a30));
            }
        }
        for (x, h) in [
            (4, 47),
            (15, 39),
            (24, 28),
            (35, 33),
            (43, 18),
            (50, 17),
            (58, 9),
            (149, 18),
            (154, 14),
            (164, 36),
            (178, 43),
            (187, 30),
            (194, 55),
        ] {
            c.fir(f64::from(x), 115.0, f64::from(h), rgb(0x1d203b));
        }
        c.rect(128.0, 112.0, 23.0, 3.0, rgb(0x1d203b));
        c.rect(132.0, 106.0, 14.0, 7.0, rgb(0x754047));
        c.rect(132.0, 106.0, 7.0, 7.0, rgb(0xa35242));
        c.rect(142.0, 99.0, 2.0, 6.0, rgb(0x2b2339));
        for i in (0..6).map(f64::from) {
            c.rect(135.0 - i, 101.0 + i, 8.0 + i * 2.0, 1.0, rgb(0x241f37));
        }
        c.rect(134.0, 108.0, 3.0, 4.0, rgb(0xffe29a));
        c.rect(141.0, 108.0, 3.0, 2.0, rgb(0xffbd67));
        for i in (0..4).map(f64::from) {
            let x = 134.0 + r.next() * 4.0;
            let w = r.next() * 5.0;
            c.rect(x, 115.0 + i * 2.0, w, 1.0, rgba(0xffbf_6ea8));
        }
        for (x, h) in [
            (0, 72),
            (11, 61),
            (22, 40),
            (33, 28),
            (40, 21),
            (46, 14),
            (55, 10),
            (151, 16),
            (161, 23),
            (173, 42),
            (184, 65),
            (195, 80),
        ] {
            c.fir(f64::from(x), 132.0, f64::from(h), rgb(0x101426));
        }
        for x in (0..196).step_by(2).map(f64::from) {
            let y = 146.0 - ((x - 98.0).abs() / 98.0).powi(2) * 29.0 + r.next() * 3.0;
            c.rect(x, y, 2.0, 154.0 - y, rgb(0x101426));
        }
        c.fade(
            123.0,
            150.0,
            &[(0.0, rgba(0x1114_1b00)), (1.0, rgb(0x11141b))],
        );
        Scene { still: c.0, stars }
    }

    /// The stars and the light on the water at this second.
    pub fn at(&self, seconds: f64) -> SharedPixelBuffer<Rgb8Pixel> {
        let mut c = Canvas(self.still.clone());
        let tint = |value: u32, alpha: f64| {
            let mut colour = rgb(value);
            colour[3] = alpha;
            colour
        };
        for star in &self.stars {
            let alpha = 0.5 + 0.36 * (star.phase + seconds * 1.6).sin();
            c.rect(star.x, star.y, 1.0, 1.0, tint(0xfff1c8, alpha));
            if star.phase < 0.36 {
                c.rect(star.x - 1.0, star.y, 3.0, 1.0, tint(0xffe2ae, alpha));
                c.rect(star.x, star.y - 1.0, 1.0, 3.0, tint(0xffe2ae, alpha));
            }
        }
        for i in 0..13 {
            let place = f64::from(i);
            let alpha = 0.24 + 0.23 * (seconds * 2.7 + place * 2.0).sin();
            c.rect(
                87.0 + (place * 18.0 + seconds * 0.45).sin() * 13.0,
                114.0 + place * 2.0,
                3.0 + f64::from(i % 5),
                1.0,
                tint(0xffe19f, alpha),
            );
        }
        let mut picture = SharedPixelBuffer::new(SIDE as u32, SIDE as u32);
        picture.make_mut_slice().copy_from_slice(&c.0);
        picture
    }
}

/// CSS `ease-in-out`.
pub fn ease(x: f64) -> f64 {
    if x <= 0.0 || x >= 1.0 {
        return x.clamp(0.0, 1.0);
    }
    let curve = |a: f64, b: f64, t: f64| {
        3.0 * a * t * (1.0 - t).powi(2) + 3.0 * b * t * t * (1.0 - t) + t.powi(3)
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        if curve(0.42, 0.58, middle) < x {
            low = middle;
        } else {
            high = middle;
        }
    }
    curve(0.0, 1.0, (low + high) / 2.0)
}

/// Space around the mark for the glow and the turning star, in its own units.
pub const MARGIN: f64 = 28.0;
const FULL: f64 = 86.24 / 80.0;

/// The mark as a picture. The renderer cannot turn or scale what it draws, so
/// the motion is a part of every frame. `None` keeps the mark at rest.
pub fn mark(seconds: Option<f64>) -> String {
    let (mut lift, mut lean, mut turn, mut grow) = (0.0, 0.0, 0.0, 1.0);
    if let Some(seconds) = seconds {
        let t = (seconds / RHYTHM).rem_euclid(1.0);
        let wave = ease(if t < 0.5 { t * 2.0 } else { 2.0 - t * 2.0 });
        lift = 2.0 - 7.0 * wave;
        lean = -3.0 + 6.0 * wave;
        (turn, grow) = match t {
            t if t < 0.25 => (0.0, 0.9),
            t if t < 0.55 => {
                let k = ease((t - 0.25) / 0.3);
                (90.0 * k, 0.9 + 0.35 * k)
            }
            t if t < 0.85 => {
                let k = ease((t - 0.55) / 0.3);
                (90.0 + 90.0 * k, 1.25 - 0.35 * k)
            }
            _ => (180.0, 0.9),
        };
    }
    let (x, y) = (-MARGIN, -MARGIN);
    let (w, h) = (80.0 + 2.0 * MARGIN, 64.0 + 2.0 * MARGIN);
    let lift = lift / FULL;
    let blur = 11.0 / FULL;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{x} {y} {w} {h}" fill="#ffda91"><filter id="g" filterUnits="userSpaceOnUse" x="{x}" y="{y}" width="{w}" height="{h}"><feDropShadow dx="0" dy="0" stdDeviation="{blur}" flood-color="#ffd17a" flood-opacity="0.267"/></filter><g filter="url(#g)"><g transform="translate(0 {lift}) rotate({lean} 40 32)"><path d="M12 30a27 27 0 0 1 43-19l-5 5a20 20 0 0 0-31 14zm48 0a21 21 0 0 0-3-8l6-3a27 27 0 0 1 4 11zM12 38h7a21 21 0 0 0 41 0h7a28 28 0 0 1-55 0z"/><path d="M0 34q40-5 80 0-40 5-80 0z"/><path transform="translate(59 12) rotate({turn}) scale({grow}) translate(-59 -12)" d="M59 1q1 10 11 11-10 1-11 11-1-10-11-11Q58 11 59 1z"/></g></g></svg>"##
    )
}

/// Place of the running bar, in its own widths.
pub fn sweep(seconds: Option<f64>) -> f32 {
    let Some(seconds) = seconds else { return 0.0 };
    let t = (seconds / 1.15).rem_euclid(2.0);
    (1.95 * ease(if t < 1.0 { t } else { 2.0 - t })) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canvas of the sketch itself, saved while its motion was paused.
    const SKETCH: &[u8] = include_bytes!("../../assets/dusk-sketch.png");

    #[test]
    fn the_scene_repeats_the_sketch() {
        let sketch = image::load_from_memory(SKETCH).unwrap().to_rgb8();
        assert_eq!(sketch.dimensions(), (196, 196));
        let ours = Scene::new().at(0.0);
        let mut wrong = 0;
        for (pixel, theirs) in ours.as_slice().iter().zip(sketch.pixels()) {
            let far = [
                pixel.r.abs_diff(theirs[0]),
                pixel.g.abs_diff(theirs[1]),
                pixel.b.abs_diff(theirs[2]),
            ];
            wrong += usize::from(far.iter().any(|&distance| distance > 3));
        }
        assert_eq!(wrong, 0, "pixels that differ from the approved picture");
    }

    #[test]
    fn the_motion_follows_the_css() {
        assert!((ease(0.5) - 0.5).abs() < 1e-6 && ease(0.0) < 1e-6 && ease(1.0) > 0.999_999);
        assert!((ease(0.25) - 0.129).abs() < 0.001);
        assert!(mark(Some(0.0)).contains("rotate(-3 40 32)"));
        assert_eq!(mark(Some(RHYTHM)), mark(Some(0.0)));
        assert!(mark(None).contains("rotate(0 40 32)"));
        assert_eq!((sweep(Some(0.0)), sweep(None)), (0.0, 0.0));
        assert!((sweep(Some(1.15)) - 1.95).abs() < 1e-4);
    }
}
