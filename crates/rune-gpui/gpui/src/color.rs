use crate::{Pixels, Point};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hsla {
    pub h: f32,
    pub s: f32,
    pub l: f32,
    pub a: f32,
}
pub fn rgb(hex: u32) -> Rgba {
    rgba(hex << 8 | 0xff)
}
pub fn rgba(hex: u32) -> Rgba {
    let channel = |shift: u32| ((hex >> shift) & 0xff) as f32 / 255.0;
    Rgba {
        r: channel(24),
        g: channel(16),
        b: channel(8),
        a: channel(0),
    }
}
pub fn hsla(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    Hsla { h, s, l, a }
}
pub fn black() -> Hsla {
    hsla(0.0, 0.0, 0.0, 1.0)
}
pub fn white() -> Hsla {
    hsla(0.0, 0.0, 1.0, 1.0)
}
pub fn transparent_black() -> Hsla {
    hsla(0.0, 0.0, 0.0, 0.0)
}
impl Hsla {
    pub fn opacity(&self, factor: f32) -> Self {
        Self {
            a: self.a * factor.clamp(0.0, 1.0),
            ..*self
        }
    }
    pub fn alpha(&self, a: f32) -> Self {
        Self {
            a: a.clamp(0.0, 1.0),
            ..*self
        }
    }
    pub fn to_rgb(self) -> Rgba {
        self.into()
    }
}
impl From<Rgba> for Hsla {
    fn from(c: Rgba) -> Self {
        let (max, min) = (c.r.max(c.g).max(c.b), c.r.min(c.g).min(c.b));
        let (l, delta) = ((max + min) / 2.0, max - min);
        if delta == 0.0 {
            return Self {
                h: 0.0,
                s: 0.0,
                l,
                a: c.a,
            };
        }
        let s = delta / (1.0 - (2.0 * l - 1.0).abs());
        let h = if max == c.r {
            ((c.g - c.b) / delta).rem_euclid(6.0)
        } else if max == c.g {
            (c.b - c.r) / delta + 2.0
        } else {
            (c.r - c.g) / delta + 4.0
        };
        Self {
            h: h / 6.0,
            s,
            l,
            a: c.a,
        }
    }
}
impl From<Hsla> for Rgba {
    fn from(c: Hsla) -> Self {
        let chroma = (1.0 - (2.0 * c.l - 1.0).abs()) * c.s;
        let h = c.h * 6.0;
        let x = chroma * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
        let (r, g, b) = match h as i32 {
            0 => (chroma, x, 0.0),
            1 => (x, chroma, 0.0),
            2 => (0.0, chroma, x),
            3 => (0.0, x, chroma),
            4 => (x, 0.0, chroma),
            _ => (chroma, 0.0, x),
        };
        let m = c.l - chroma / 2.0;
        Self {
            r: r + m,
            g: g + m,
            b: b + m,
            a: c.a,
        }
    }
}
/// GPUI's solid colours, as Rune's.
pub fn rune_color(c: Hsla) -> rune::Color {
    let c = Rgba::from(c);
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    rune::Color::srgba_u8(byte(c.r), byte(c.g), byte(c.b), byte(c.a))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Background(pub(crate) Hsla);
impl Background {
    pub fn color(self) -> Hsla {
        self.0
    }
}
impl From<Hsla> for Background {
    fn from(c: Hsla) -> Self {
        Self(c)
    }
}
impl From<Rgba> for Background {
    fn from(c: Rgba) -> Self {
        Self(c.into())
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BorderStyle {
    #[default]
    Solid,
    Dashed,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoxShadow {
    pub color: Hsla,
    pub offset: Point<Pixels>,
    pub blur_radius: Pixels,
    pub spread_radius: Pixels,
    pub inset: bool,
}
