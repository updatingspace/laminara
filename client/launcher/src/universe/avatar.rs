//! The player model in the profile: a small software rasteriser.
//!
//! Distances are skin pixels, y points down and z points at the viewer, as in
//! the reference mock-up. Every skin pixel is one flat quad, so edges stay crisp.

use image::RgbaImage;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use super::skin::Skin;

const PERSPECTIVE: f32 = 1300.0;
const START_ANGLE: f32 = -29.0;
const TILT: f32 = -10.0;
const TOP_SPEED: f32 = 1.3;
const INERTIA_MS: f32 = 150.0;
const SAMPLES: usize = 2;
const LARGEST_SIDE: f32 = 2400.0;

#[derive(Clone, Copy)]
struct Matrix([[f32; 4]; 3]);

impl Matrix {
    const ONE: Matrix = Matrix([
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ]);

    fn then(self, next: Matrix) -> Matrix {
        let mut out = [[0.0; 4]; 3];
        for (row, target) in out.iter_mut().enumerate() {
            for (column, cell) in target.iter_mut().enumerate() {
                *cell = (0..3)
                    .map(|at| self.0[row][at] * next.0[at][column])
                    .sum::<f32>();
            }
            target[3] += self.0[row][3];
        }
        Matrix(out)
    }

    fn shift(self, x: f32, y: f32, z: f32) -> Matrix {
        let mut next = Matrix::ONE;
        (next.0[0][3], next.0[1][3], next.0[2][3]) = (x, y, z);
        self.then(next)
    }

    fn stretch(self, x: f32, y: f32, z: f32) -> Matrix {
        let mut next = Matrix::ONE;
        (next.0[0][0], next.0[1][1], next.0[2][2]) = (x, y, z);
        self.then(next)
    }

    fn turn_x(self, degrees: f32) -> Matrix {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let mut next = Matrix::ONE;
        next.0[1] = [0.0, cos, -sin, 0.0];
        next.0[2] = [0.0, sin, cos, 0.0];
        self.then(next)
    }

    fn turn_y(self, degrees: f32) -> Matrix {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let mut next = Matrix::ONE;
        next.0[0] = [cos, 0.0, sin, 0.0];
        next.0[2] = [-sin, 0.0, cos, 0.0];
        self.then(next)
    }

    fn turn_z(self, degrees: f32) -> Matrix {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let mut next = Matrix::ONE;
        next.0[0] = [cos, -sin, 0.0, 0.0];
        next.0[1] = [sin, cos, 0.0, 0.0];
        self.then(next)
    }

    fn apply(&self, [x, y, z]: [f32; 3]) -> [f32; 3] {
        self.0
            .map(|row| row[0] * x + row[1] * y + row[2] * z + row[3])
    }
}

struct Quad {
    corners: [[f32; 3]; 4],
    color: [u8; 3],
    /// Skin faces are visible from outside only, relief walls from both sides.
    solid: bool,
}

struct Body {
    head: Vec<Quad>,
    chest: Vec<Quad>,
    arms: [Vec<Quad>; 2],
    legs: [Vec<Quad>; 2],
}

struct Part {
    size: [u32; 3],
    base: [u32; 2],
    outer: [u32; 2],
    relief: f32,
}

fn lit(color: [u8; 4], light: f32) -> [u8; 3] {
    [0, 1, 2].map(|index| (f32::from(color[index]) * light).round().min(255.0) as u8)
}

impl Part {
    fn quads(&self, sheet: &RgbaImage) -> Vec<Quad> {
        let [w, h, d] = self.size;
        // Texture corner, face size, rotation (yaw, pitch), depth and light.
        let faces: [([u32; 4], (f32, f32), u32, f32); 6] = [
            ([d, d, w, h], (0.0, 0.0), d, 1.0),
            ([2 * d + w, d, w, h], (180.0, 0.0), d, 0.84),
            ([0, d, d, h], (-90.0, 0.0), w, 0.76),
            ([d + w, d, d, h], (90.0, 0.0), w, 0.83),
            ([d, 0, w, d], (0.0, 90.0), h, 1.12),
            ([d + w, 0, w, d], (0.0, -90.0), h, 0.64),
        ];
        let mut quads = Vec::new();
        for (area, (yaw, pitch), depth, light) in faces {
            let place = Matrix::ONE.turn_y(yaw).turn_x(pitch);
            for (corner, relief) in [(self.base, 0.0), (self.outer, self.relief)] {
                face(sheet, corner, area, place, depth, light, relief, &mut quads);
            }
        }
        quads
    }
}

#[allow(clippy::too_many_arguments)]
fn face(
    sheet: &RgbaImage,
    corner: [u32; 2],
    [u, v, width, height]: [u32; 4],
    place: Matrix,
    depth: u32,
    light: f32,
    relief: f32,
    quads: &mut Vec<Quad>,
) {
    let outer = relief > 0.0;
    let at = |x: i64, y: i64| -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x >= i64::from(width) || y >= i64::from(height) {
            return None;
        }
        let pixel = sheet
            .get_pixel(corner[0] + u + x as u32, corner[1] + v + y as u32)
            .0;
        // The game draws the inner layer opaque.
        (!outer || pixel[3] > 25).then_some(pixel)
    };
    let front = depth as f32 / 2.0 + relief;
    let across = |x: i64| (x as f32 / width as f32 - 0.5) * (width as f32 + 2.0 * relief);
    let down = |y: i64| (y as f32 / height as f32 - 0.5) * (height as f32 + 2.0 * relief);
    let mut push = |corners: [[f32; 3]; 4], color: [u8; 3], solid: bool| {
        quads.push(Quad {
            corners: corners.map(|corner| place.apply(corner)),
            color,
            solid,
        });
    };
    for y in 0..i64::from(height) {
        for x in 0..i64::from(width) {
            if let Some(pixel) = at(x, y) {
                let (left, right, top, bottom) = (across(x), across(x + 1), down(y), down(y + 1));
                push(
                    [
                        [left, top, front],
                        [right, top, front],
                        [right, bottom, front],
                        [left, bottom, front],
                    ],
                    lit(pixel, light),
                    true,
                );
            }
        }
    }
    if !outer {
        return;
    }
    // Each exposed pixel edge goes back down to the body.
    let back = front - relief;
    for y in 0..=i64::from(height) {
        for x in 0..=i64::from(width) {
            let here = at(x, y);
            if y < i64::from(height) {
                let before = at(x - 1, y);
                if here.is_some() != before.is_some()
                    && let Some(pixel) = here.or(before)
                {
                    let (line, top, bottom) = (across(x), down(y), down(y + 1));
                    push(
                        [
                            [line, top, front],
                            [line, top, back],
                            [line, bottom, back],
                            [line, bottom, front],
                        ],
                        lit(pixel, light * (1.0 - 85.0 / 255.0)),
                        false,
                    );
                }
            }
            if x < i64::from(width) {
                let before = at(x, y - 1);
                if here.is_some() != before.is_some()
                    && let Some(pixel) = here.or(before)
                {
                    let (line, left, right) = (down(y), across(x), across(x + 1));
                    push(
                        [
                            [left, line, front],
                            [right, line, front],
                            [right, line, back],
                            [left, line, back],
                        ],
                        lit(pixel, light * (1.0 - 102.0 / 255.0)),
                        false,
                    );
                }
            }
        }
    }
}

fn build(skin: &Skin, slim: bool) -> Body {
    let arm = if slim { 3 } else { 4 };
    let part = |size, base, outer, relief: f32| {
        Part {
            size,
            base,
            outer,
            relief: relief / 12.0,
        }
        .quads(&skin.pixels)
    };
    Body {
        head: part([8, 8, 8], [0, 0], [32, 0], 6.0),
        chest: part([8, 12, 4], [16, 16], [16, 32], 4.0),
        arms: [
            part([arm, 12, 4], [40, 16], [40, 32], 4.0),
            part([arm, 12, 4], [32, 48], [48, 48], 4.0),
        ],
        legs: [
            part([4, 12, 4], [0, 16], [0, 32], 3.0),
            part([4, 12, 4], [16, 48], [0, 48], 3.0),
        ],
    }
}

/// Time, yaw and pitch. The holds let the gaze settle before the next turn.
const LOOKS: [[f32; 3]; 17] = [
    [0.0, 0.0, 0.0],
    [1.3, 0.0, 0.0],
    [2.2, 21.0, 5.0],
    [3.5, 21.0, 5.0],
    [4.1, 14.0, 9.0],
    [5.3, 0.0, 0.0],
    [7.6, 0.0, 0.0],
    [8.4, -15.0, -6.0],
    [9.8, -15.0, -6.0],
    [10.6, 3.0, -2.0],
    [11.6, 0.0, 0.0],
    [14.2, 0.0, 0.0],
    [15.0, 9.0, -11.0],
    [16.0, 9.0, -11.0],
    [17.1, 18.0, 1.0],
    [18.4, 0.0, 0.0],
    [20.0, 0.0, 0.0],
];

fn gaze(time: f32) -> (f32, f32) {
    let t = time.rem_euclid(LOOKS[LOOKS.len() - 1][0]);
    let next = LOOKS
        .iter()
        .position(|look| look[0] > t)
        .unwrap_or(LOOKS.len() - 1);
    let ([start, yaw, pitch], [end, next_yaw, next_pitch]) = (LOOKS[next - 1], LOOKS[next]);
    let u = (t - start) / (end - start);
    let ease = u * u * (3.0 - 2.0 * u);
    (
        yaw + (next_yaw - yaw) * ease,
        pitch + (next_pitch - pitch) * ease,
    )
}

pub struct Avatar {
    body: Body,
    slim: bool,
    angle: f32,
    speed: f32,
    elapsed: f32,
    pub paused: bool,
    dragging: bool,
    frame: Frame,
}

impl Avatar {
    pub fn new(skin: &Skin, slim: bool, paused: bool) -> Self {
        Avatar {
            body: build(skin, slim),
            slim,
            angle: START_ANGLE,
            speed: 0.0,
            elapsed: 0.0,
            paused,
            dragging: false,
            frame: Frame::default(),
        }
    }

    pub fn dress(&mut self, skin: &Skin, slim: bool) {
        self.body = build(skin, slim);
        self.slim = slim;
    }

    pub fn degrees(&self) -> i32 {
        (self.angle.round() as i32).rem_euclid(360)
    }

    /// Zero faces the viewer, anything else is a step.
    pub fn turn(&mut self, degrees: f32) {
        self.speed = 0.0;
        self.angle = if degrees == 0.0 {
            0.0
        } else {
            self.angle + degrees
        };
    }

    pub fn grab(&mut self) {
        self.dragging = true;
        self.speed = 0.0;
    }

    pub fn drag(&mut self, pixels: f32, milliseconds: f32) {
        if !self.dragging || pixels == 0.0 {
            return;
        }
        let turn = pixels * 0.9;
        self.speed = (turn / milliseconds.max(4.0)).clamp(-TOP_SPEED, TOP_SPEED);
        self.angle += turn;
    }

    pub fn release(&mut self, still: bool) {
        self.dragging = false;
        if still {
            self.speed = 0.0;
        }
    }

    /// Whether another frame is needed.
    pub fn moving(&self) -> bool {
        !self.paused || (!self.dragging && self.speed.abs() >= 0.004)
    }

    pub fn advance(&mut self, milliseconds: f32) {
        if !self.paused {
            self.elapsed += milliseconds.min(64.0) / 1000.0;
        }
        if !self.dragging && self.speed != 0.0 {
            let fade = (-milliseconds.min(40.0) / INERTIA_MS).exp();
            self.angle += self.speed * INERTIA_MS * (1.0 - fade);
            self.speed *= fade;
            if self.speed.abs() < 0.004 {
                self.speed = 0.0;
            }
        }
    }

    /// Joint positions: the torso breathes from the hips, the arms swing from the
    /// shoulders and follow the head a little later.
    fn pose(&self, root: Matrix) -> [Matrix; 6] {
        let time = self.elapsed;
        let breath = (time * 1.78).sin();
        let sway = (time * 1.12).sin();
        let lift = 0.13 * (1.0 + breath);
        let shift = 0.20 * sway;
        let (yaw, pitch) = gaze(time);
        let follow = gaze(time - 0.22).0 * 0.21;
        let chest = root
            .shift(0.0, 4.0, 0.0)
            .turn_y(follow)
            .turn_z(shift * 4.77)
            .stretch(1.0, 1.0 + lift / 12.0, 1.0)
            .shift(0.0, -6.0, 0.0);
        let head = root
            .shift(shift, -8.0 - lift, 0.0)
            .turn_y(yaw + 2.3 * (time * 0.94).sin())
            .turn_x(pitch + 1.7 * (time * 1.78 - 0.5).sin())
            .turn_z(-1.4 * sway - yaw * 0.1)
            .shift(0.0, -4.0, 0.0);
        let shoulder = |side: f32| {
            let swing = side * (4.0 * (time * 1.44 + 0.4).sin() - follow * 0.7) + 1.5 * breath;
            let spread = side * (4.6 + 1.4 * breath) + sway;
            root.shift(shift, -6.0 - lift, 0.0)
                .turn_y(follow)
                .shift(side * if self.slim { 5.8 } else { 6.3 }, 0.0, 0.0)
                .turn_z(-spread)
                .turn_x(swing)
                .shift(0.0, 4.0, 0.0)
        };
        let leg = |side: f32| {
            root.shift(side * 26.0 / 12.0, 10.0, 0.0)
                .turn_z(side * -1.6)
        };
        [
            head,
            chest,
            shoulder(-1.0),
            shoulder(1.0),
            leg(-1.0),
            leg(1.0),
        ]
    }

    /// Draws the figure in the middle of a stage given in logical pixels.
    pub fn render(&mut self, width: f32, height: f32, scale: f32) -> Image {
        let scale = scale
            .min(LARGEST_SIDE / width.max(1.0))
            .min(LARGEST_SIDE / height.max(1.0));
        let pixel = (height / 37.0).min(width / 22.0);
        let root = Matrix::ONE
            .turn_x(TILT)
            .turn_y(self.angle)
            .stretch(pixel, pixel, pixel);
        let joints = self.pose(root);
        let mut frame = std::mem::take(&mut self.frame);
        frame.begin(
            (width * scale).round().max(1.0) as usize,
            (height * scale).round().max(1.0) as usize,
        );
        let camera = Camera {
            center: [width / 2.0, height / 2.0],
            scale: scale * SAMPLES as f32,
        };
        let body = &self.body;
        let parts = [
            &body.head,
            &body.chest,
            &body.arms[0],
            &body.arms[1],
            &body.legs[0],
            &body.legs[1],
        ];
        for (joint, quads) in joints.iter().zip(parts) {
            for quad in quads {
                frame.quad(
                    quad.corners.map(|corner| camera.see(joint.apply(corner))),
                    quad,
                );
            }
        }
        let image = frame.finish();
        self.frame = frame;
        image
    }
}

struct Camera {
    center: [f32; 2],
    scale: f32,
}

impl Camera {
    fn see(&self, [x, y, z]: [f32; 3]) -> [f32; 3] {
        let near = PERSPECTIVE / (PERSPECTIVE - z);
        [
            (self.center[0] + x * near) * self.scale,
            (self.center[1] + y * near) * self.scale,
            near,
        ]
    }
}

#[derive(Default)]
struct Frame {
    width: usize,
    height: usize,
    depth: Vec<f32>,
    color: Vec<[u8; 4]>,
}

impl Frame {
    fn begin(&mut self, width: usize, height: usize) {
        (self.width, self.height) = (width * SAMPLES, height * SAMPLES);
        let count = self.width * self.height;
        self.depth.clear();
        self.depth.resize(count, 0.0);
        self.color.clear();
        self.color.resize(count, [0; 4]);
    }

    fn quad(&mut self, points: [[f32; 3]; 4], quad: &Quad) {
        let area = |a: [f32; 3], b: [f32; 3], c: [f32; 3]| {
            (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
        };
        let facing = area(points[0], points[1], points[2]) + area(points[0], points[2], points[3]);
        if facing == 0.0 || (quad.solid && facing < 0.0) {
            return;
        }
        let points = if facing < 0.0 {
            [points[3], points[2], points[1], points[0]]
        } else {
            points
        };
        // A relief wall may lie exactly in the plane of the next face. The face wins.
        let points = if quad.solid {
            points
        } else {
            points.map(|[x, y, near]| [x, y, near - 0.0004])
        };
        self.triangle([points[0], points[1], points[2]], quad.color);
        self.triangle([points[0], points[2], points[3]], quad.color);
    }

    /// Clockwise on screen. The top-left rule leaves no seams between neighbours.
    fn triangle(&mut self, [a, b, c]: [[f32; 3]; 3], color: [u8; 3]) {
        let edge = |from: [f32; 3], to: [f32; 3], x: f32, y: f32| {
            (to[0] - from[0]) * (y - from[1]) - (to[1] - from[1]) * (x - from[0])
        };
        let area = edge(a, b, c[0], c[1]);
        if area <= 0.0 {
            return;
        }
        let owns =
            |from: [f32; 3], to: [f32; 3]| to[1] < from[1] || (to[1] == from[1] && to[0] > from[0]);
        let bound = |axis: usize, limit: usize| {
            let low = a[axis].min(b[axis]).min(c[axis]).floor().max(0.0) as usize;
            let high = a[axis].max(b[axis]).max(c[axis]).ceil().max(0.0) as usize;
            low..high.min(limit)
        };
        let sides = [(b, c), (c, a), (a, b)].map(|(from, to)| (from, to, owns(from, to)));
        let columns = bound(0, self.width);
        for row in bound(1, self.height) {
            let y = row as f32 + 0.5;
            for column in columns.clone() {
                let x = column as f32 + 0.5;
                let mut weight = [0.0; 3];
                let mut inside = true;
                for (value, (from, to, owned)) in weight.iter_mut().zip(&sides) {
                    *value = edge(*from, *to, x, y);
                    inside &= *value > 0.0 || (*value == 0.0 && *owned);
                }
                if !inside {
                    continue;
                }
                let near = (weight[0] * a[2] + weight[1] * b[2] + weight[2] * c[2]) / area;
                let at = row * self.width + column;
                if near > self.depth[at] {
                    self.depth[at] = near;
                    self.color[at] = [color[0], color[1], color[2], 255];
                }
            }
        }
    }

    fn finish(&self) -> Image {
        let (width, height) = (self.width / SAMPLES, self.height / SAMPLES);
        let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
        for (y, row) in out.make_mut_slice().chunks_exact_mut(width).enumerate() {
            for (x, pixel) in row.iter_mut().enumerate() {
                let mut sum = [0u32; 4];
                for dy in 0..SAMPLES {
                    let start = (y * SAMPLES + dy) * self.width + x * SAMPLES;
                    for sample in &self.color[start..start + SAMPLES] {
                        for (total, value) in sum.iter_mut().zip(sample) {
                            *total += u32::from(*value);
                        }
                    }
                }
                // Uncovered samples are zero, so the sum is already premultiplied.
                let count = (SAMPLES * SAMPLES) as u32;
                *pixel = Rgba8Pixel::new(
                    (sum[0] / count) as u8,
                    (sum[1] / count) as u8,
                    (sum[2] / count) as u8,
                    (sum[3] / count) as u8,
                );
            }
        }
        Image::from_rgba8_premultiplied(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::universe::skin::stand_in;

    fn pixels(avatar: &mut Avatar) -> Vec<Rgba8Pixel> {
        avatar
            .render(220.0, 370.0, 1.0)
            .to_rgba8_premultiplied()
            .unwrap()
            .as_slice()
            .to_vec()
    }

    #[test]
    fn the_figure_has_no_holes() {
        let mut avatar = Avatar::new(&stand_in(false), false, true);
        for angle in [0.0, 45.0, 90.0, 200.0] {
            avatar.angle = angle;
            let shot = pixels(&mut avatar);
            // A column through the chest must be covered from belt to neck.
            for y in 150..220 {
                assert_eq!(shot[y * 220 + 110].a, 255, "angle {angle}, row {y}");
            }
            assert_eq!(shot[0].a, 0);
        }
    }

    #[test]
    fn front_and_back_differ_and_slim_arms_are_narrower() {
        let mut avatar = Avatar::new(&stand_in(false), false, true);
        avatar.turn(0.0);
        let front = pixels(&mut avatar);
        let covered = |shot: &[Rgba8Pixel]| shot.iter().filter(|pixel| pixel.a > 0).count();
        avatar.dress(&stand_in(false), true);
        assert!(covered(&pixels(&mut avatar)) < covered(&front));
        avatar.dress(&stand_in(false), false);
        avatar.turn(180.0);
        assert!(pixels(&mut avatar) != front);
    }

    #[test]
    fn a_pause_freezes_the_pose_and_dragging_leaves_inertia() {
        let mut avatar = Avatar::new(&stand_in(false), false, true);
        assert!(!avatar.moving());
        avatar.advance(500.0);
        assert_eq!(avatar.elapsed, 0.0);
        avatar.grab();
        avatar.drag(20.0, 16.0);
        avatar.release(false);
        assert!(avatar.moving());
        let before = avatar.angle;
        for _ in 0..200 {
            avatar.advance(16.0);
        }
        assert!(avatar.angle > before && !avatar.moving());
        avatar.turn(0.0);
        assert_eq!(avatar.degrees(), 0);
    }
}
