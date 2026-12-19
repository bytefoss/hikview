//! Digital zoom: which part of the picture a camera window shows. Shared by the Windows and
//! macOS windows. Points are fractions of the picture (0..1, top-left origin).

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zoom {
    /// Magnification, 1 (whole picture) to `MAX`.
    pub z: f64,
    /// Centre of the visible part.
    pub cx: f64,
    pub cy: f64,
}

pub const MAX: f64 = 8.0;
/// How long the minimap stays up after the last zoom or pan, in seconds.
pub const MINIMAP_SECS: f64 = 1.5;
const MARGIN: f64 = 12.0;

impl Default for Zoom {
    fn default() -> Self {
        Zoom {
            z: 1.0,
            cx: 0.5,
            cy: 0.5,
        }
    }
}

impl Zoom {
    /// Visible part as (left, top, size), size being the same fraction in both directions.
    pub fn view(&self) -> (f64, f64, f64) {
        let w = 1.0 / self.z;
        (self.cx - w / 2.0, self.cy - w / 2.0, w)
    }

    /// Zooms by `factor` keeping the point under the cursor still; `u`, `v` are the cursor's
    /// position as fractions of the shown picture.
    pub fn zoom_at(&mut self, factor: f64, u: f64, v: f64) {
        let (x0, y0, w) = self.view();
        let (u, v) = (u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        let (px, py) = (x0 + u * w, y0 + v * w);
        self.z = (self.z * factor).clamp(1.0, MAX);
        let w = 1.0 / self.z;
        self.cx = px - u * w + w / 2.0;
        self.cy = py - v * w + w / 2.0;
        self.clamp();
    }

    /// Drags the picture by (`du`, `dv`), as fractions of the shown picture.
    pub fn pan(&mut self, du: f64, dv: f64) {
        let w = 1.0 / self.z;
        self.cx -= du * w;
        self.cy -= dv * w;
        self.clamp();
    }

    /// Minimap for a picture shown `w` x `h` pixels: the whole picture (outer) and the visible
    /// part (inner), as (x, y, width, height) from the picture's top-left corner. The outer box
    /// sits in the top-right corner.
    pub fn minimap(&self, w: f64, h: f64) -> ([f64; 4], [f64; 4]) {
        let mw = (w * 0.2).clamp(80.0, 200.0).min(w - 2.0 * MARGIN).max(1.0);
        let mh = mw * h / w.max(1.0);
        let (ox, oy) = (w - mw - MARGIN, MARGIN);
        let (x0, y0, s) = self.view();
        (
            [ox, oy, mw, mh],
            [ox + x0 * mw, oy + y0 * mh, s * mw, s * mh],
        )
    }

    fn clamp(&mut self) {
        let h = 0.5 / self.z;
        self.cx = self.cx.clamp(h, 1.0 - h);
        self.cy = self.cy.clamp(h, 1.0 - h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn whole_picture_at_1x() {
        assert_eq!(Zoom::default().view(), (0.0, 0.0, 1.0));
        let mut z = Zoom::default();
        z.zoom_at(0.5, 0.9, 0.1); // can't zoom out past the whole picture
        z.pan(0.3, 0.3);
        assert_eq!(z, Zoom::default());
    }

    #[test]
    fn point_under_cursor_stays_put() {
        let mut z = Zoom::default();
        z.zoom_at(2.0, 0.25, 0.75); // picture point (0.25, 0.75)
        let (x0, y0, w) = z.view();
        assert!(close(z.z, 2.0) && close(w, 0.5));
        assert!(close(x0 + 0.25 * w, 0.25) && close(y0 + 0.75 * w, 0.75));
        z.zoom_at(1.5, 0.5, 0.5);
        let (x0, y0, w) = z.view();
        assert!(close(x0 + 0.5 * w, 0.375) && close(y0 + 0.5 * w, 0.625));
    }

    #[test]
    fn stays_inside_the_picture() {
        let mut z = Zoom::default();
        z.zoom_at(100.0, 1.0, 0.0); // corner, past the limit
        assert!(close(z.z, MAX));
        let (x0, y0, w) = z.view();
        assert!(close(x0 + w, 1.0) && close(y0, 0.0));
        z.pan(-50.0, 50.0); // drag the picture left and down: the view stops at the right and top edges
        let (x0, y0, w) = z.view();
        assert!(close(x0 + w, 1.0) && close(y0, 0.0));
        z.pan(50.0, -50.0); // and back past the other edges
        let (x0, y0, w) = z.view();
        assert!(close(x0, 0.0) && close(y0 + w, 1.0));
    }

    #[test]
    fn minimap_in_top_right_corner() {
        let mut z = Zoom::default();
        let (o, i) = z.minimap(1600.0, 900.0);
        assert_eq!(o, [1600.0 - 200.0 - 12.0, 12.0, 200.0, 112.5]); // capped at 200 px wide
        assert_eq!(i, o); // 1x: the whole picture is visible
        z.zoom_at(4.0, 0.0, 1.0); // bottom-left quarter
        let (o, i) = z.minimap(1600.0, 900.0);
        assert!(close(i[0], o[0]) && close(i[1] + i[3], o[1] + o[3]));
        assert!(close(i[2], 50.0) && close(i[3], 28.125));
    }
}
