//! The tray menu's icons, drawn at startup from a few strokes instead of shipped as images
//! (no image files, no PNG decoder at runtime). Windows draws menu bitmaps at 16×16, so
//! that is the size; the colour follows the menu's text (white on a dark menu, black on a
//! light one).

/// Pixels per side: what muda hands to Windows for a menu item's bitmap.
pub const SIZE: u32 = 16;
/// Stroke width in px.
const W: f32 = 1.2;
/// Subsamples per pixel side for anti-aliasing.
const SS: u32 = 4;

#[derive(Clone, Copy)]
pub enum Shape {
    /// A stroked segment: x1, y1, x2, y2.
    Line(f32, f32, f32, f32),
    /// A stroked arc: centre x, y, radius, from and to in degrees (0 = right, clockwise on
    /// screen); drawn from `from` clockwise to `to`.
    Arc(f32, f32, f32, f32, f32),
}

pub type Icon = &'static [Shape];

/// "Manage agents…": two sliders. Straight strokes sit on pixel centres (x.5) so they stay
/// sharp.
pub const MANAGE: Icon = &[
    Shape::Line(1.5, 4.5, 7.75, 4.5),
    Shape::Arc(10.0, 4.5, 2.25, 0.0, 360.0),
    Shape::Line(12.25, 4.5, 13.5, 4.5),
    Shape::Line(1.5, 11.5, 2.75, 11.5),
    Shape::Arc(5.0, 11.5, 2.25, 0.0, 360.0),
    Shape::Line(7.25, 11.5, 13.5, 11.5),
];

/// "Refresh now": a clockwise arrow.
pub const REFRESH: Icon = &[
    Shape::Arc(7.5, 8.5, 5.0, -40.0, 270.0),
    Shape::Line(5.5, 1.5, 7.5, 3.5),
    Shape::Line(5.5, 5.5, 7.5, 3.5),
];

/// "Check for updates": a download arrow onto a line.
pub const UPDATE: Icon = &[
    Shape::Line(7.5, 1.5, 7.5, 10.5),
    Shape::Line(4.0, 7.0, 7.5, 10.5),
    Shape::Line(11.0, 7.0, 7.5, 10.5),
    Shape::Line(2.5, 13.5, 12.5, 13.5),
];

/// "Quit": a power symbol.
pub const QUIT: Icon = &[Shape::Arc(7.5, 8.5, 5.5, -50.0, 230.0), Shape::Line(7.5, 1.5, 7.5, 7.5)];

/// The icon as 16×16 RGBA in this colour.
pub fn render(icon: Icon, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut hits = 0;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    hits += icon.iter().any(|s| covers(*s, x, y)) as u32;
                }
            }
            out.extend_from_slice(&rgb);
            out.push((hits * 255 / (SS * SS)) as u8);
        }
    }
    out
}

fn covers(s: Shape, x: f32, y: f32) -> bool {
    match s {
        Shape::Line(x1, y1, x2, y2) => seg_dist(x, y, x1, y1, x2, y2) <= W / 2.0,
        Shape::Arc(cx, cy, r, from, to) => {
            let (dx, dy) = (x - cx, y - cy);
            let on_ring = ((dx * dx + dy * dy).sqrt() - r).abs() <= W / 2.0;
            let span = (to - from).rem_euclid(360.0);
            if span == 0.0 {
                return on_ring; // a full circle
            }
            let a = (dy.atan2(dx).to_degrees() - from).rem_euclid(360.0);
            if a <= span {
                return on_ring;
            }
            // Round caps at both ends.
            let end = |deg: f32| {
                let t = deg.to_radians();
                let (ex, ey) = (cx + r * t.cos(), cy + r * t.sin());
                ((x - ex).powi(2) + (y - ey).powi(2)).sqrt() <= W / 2.0
            };
            end(from) || end(to)
        }
    }
}

/// Distance from (x, y) to the segment, so a line gets round caps.
fn seg_dist(x: f32, y: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let (vx, vy) = (x2 - x1, y2 - y1);
    let len2 = vx * vx + vy * vy;
    let t = if len2 == 0.0 { 0.0 } else { (((x - x1) * vx + (y - y1) * vy) / len2).clamp(0.0, 1.0) };
    ((x - x1 - t * vx).powi(2) + (y - y1 - t * vy).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_are_drawn_inside_the_square() {
        for icon in [MANAGE, REFRESH, UPDATE, QUIT] {
            let px = render(icon, [255, 255, 255]);
            assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
            let alpha: Vec<u8> = px.chunks(4).map(|p| p[3]).collect();
            // Something is drawn, nothing is solid, and the strokes stay off the far edges.
            let inked = alpha.iter().filter(|&&a| a > 128).count();
            assert!((20..150).contains(&inked), "{inked} px inked");
            let edge = |i: usize| i % 16 == 0 || i % 16 == 15;
            assert!(alpha.iter().enumerate().all(|(i, &a)| !edge(i) || a < 160));
        }
    }

    #[test]
    fn full_circle_and_arc_gap() {
        // A ring of radius 5 centred at (8, 8): its rightmost point is inked.
        assert!(covers(Shape::Arc(8.0, 8.0, 5.0, 0.0, 360.0), 13.0, 8.0));
        // An arc that leaves out the top (-60°..-120°): the top point isn't.
        assert!(!covers(Shape::Arc(8.0, 8.0, 5.0, -60.0, 240.0), 8.0, 3.0));
        assert!(covers(Shape::Arc(8.0, 8.0, 5.0, -60.0, 240.0), 8.0, 13.0));
    }
}
