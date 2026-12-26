//! GPUI's geometry vocabulary.
use std::fmt::{self, Debug, Display};
use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

macro_rules! scalar {
    ($($name:ident)*) => {$(
        #[derive(Clone, Copy, Default, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
        #[repr(transparent)]
        pub struct $name(pub f32);
        impl $name {
            pub const ZERO: Self = Self(0.0);
            pub const MAX: Self = Self(f32::MAX);
            pub const fn as_f32(self) -> f32 { self.0 }
            pub fn to_f64(self) -> f64 { f64::from(self.0) }
            pub fn abs(self) -> Self { Self(self.0.abs()) }
            pub fn floor(self) -> Self { Self(self.0.floor()) }
            pub fn ceil(self) -> Self { Self(self.0.ceil()) }
            pub fn round(self) -> Self { Self(self.0.round()) }
            pub fn max(self, other: Self) -> Self { Self(self.0.max(other.0)) }
            pub fn min(self, other: Self) -> Self { Self(self.0.min(other.0)) }
            pub fn clamp(self, low: Self, high: Self) -> Self { self.max(low).min(high) }
            pub fn is_zero(self) -> bool { self.0 == 0.0 }
        }
        impl Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}px", self.0) }
        }
        impl Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}px", self.0) }
        }
        impl Add for $name { type Output = Self; fn add(self, o: Self) -> Self { Self(self.0 + o.0) } }
        impl Sub for $name { type Output = Self; fn sub(self, o: Self) -> Self { Self(self.0 - o.0) } }
        impl Neg for $name { type Output = Self; fn neg(self) -> Self { Self(-self.0) } }
        impl AddAssign for $name { fn add_assign(&mut self, o: Self) { self.0 += o.0 } }
        impl SubAssign for $name { fn sub_assign(&mut self, o: Self) { self.0 -= o.0 } }
        impl Mul<f32> for $name { type Output = Self; fn mul(self, o: f32) -> Self { Self(self.0 * o) } }
        impl Mul<$name> for f32 { type Output = $name; fn mul(self, o: $name) -> $name { $name(self * o.0) } }
        impl Mul for $name { type Output = Self; fn mul(self, o: Self) -> Self { Self(self.0 * o.0) } }
        impl Div<f32> for $name { type Output = Self; fn div(self, o: f32) -> Self { Self(self.0 / o) } }
        impl Div for $name { type Output = f32; fn div(self, o: Self) -> f32 { self.0 / o.0 } }
        impl From<$name> for f32 { fn from(v: $name) -> f32 { v.0 } }
        impl From<$name> for f64 { fn from(v: $name) -> f64 { f64::from(v.0) } }
        impl From<f32> for $name { fn from(v: f32) -> Self { Self(v) } }
        impl From<f64> for $name { fn from(v: f64) -> Self { Self(v as f32) } }
        impl From<u32> for $name { fn from(v: u32) -> Self { Self(v as f32) } }
        impl std::iter::Sum for $name { fn sum<I: Iterator<Item = Self>>(i: I) -> Self { Self(i.map(|v| v.0).sum()) } }
    )*};
}
scalar!(Pixels ScaledPixels);

impl Pixels {
    pub fn scale(self, factor: f32) -> ScaledPixels {
        ScaledPixels(self.0 * factor)
    }
}

pub const fn px(value: f32) -> Pixels {
    Pixels(value)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rems(pub f32);
pub const fn rems(value: f32) -> Rems {
    Rems(value)
}
/// Rune has no root font size; GPUI's default is 16 points.
pub(crate) const REM: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Px(f32),
    Fraction(f32),
    Auto,
}
pub type DefiniteLength = Length;
pub type AbsoluteLength = Length;
impl Default for Length {
    fn default() -> Self {
        Self::Px(0.0)
    }
}
impl Length {
    pub(crate) fn points(self) -> Option<f32> {
        match self {
            Self::Px(v) => Some(v),
            _ => None,
        }
    }
}
impl From<Pixels> for u32 {
    fn from(v: Pixels) -> Self {
        v.0 as Self
    }
}
impl From<Pixels> for Length {
    fn from(v: Pixels) -> Self {
        Self::Px(v.0)
    }
}
impl From<Rems> for Length {
    fn from(v: Rems) -> Self {
        Self::Px(v.0 * REM)
    }
}
pub const fn relative(fraction: f32) -> Length {
    Length::Fraction(fraction)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point<T: Clone + Debug + Default + PartialEq> {
    pub x: T,
    pub y: T,
}
pub const fn point<T: Clone + Debug + Default + PartialEq>(x: T, y: T) -> Point<T> {
    Point { x, y }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size<T: Clone + Debug + Default + PartialEq> {
    pub width: T,
    pub height: T,
}
pub const fn size<T: Clone + Debug + Default + PartialEq>(width: T, height: T) -> Size<T> {
    Size { width, height }
}
macro_rules! pair {
    ($($name:ident $a:ident $b:ident)*) => {$(
        impl<T: Clone + Debug + Default + PartialEq + Add<Output = T>> Add for $name<T> {
            type Output = Self;
            fn add(self, o: Self) -> Self { Self { $a: self.$a + o.$a, $b: self.$b + o.$b } }
        }
        impl<T: Clone + Debug + Default + PartialEq + Sub<Output = T>> Sub for $name<T> {
            type Output = Self;
            fn sub(self, o: Self) -> Self { Self { $a: self.$a - o.$a, $b: self.$b - o.$b } }
        }
        impl<T: Clone + Debug + Default + PartialEq + Mul<f32, Output = T>> Mul<f32> for $name<T> {
            type Output = Self;
            fn mul(self, o: f32) -> Self { Self { $a: self.$a * o, $b: self.$b * o } }
        }
        impl<T: Clone + Debug + Default + PartialEq + Neg<Output = T>> Neg for $name<T> {
            type Output = Self;
            fn neg(self) -> Self { Self { $a: -self.$a, $b: -self.$b } }
        }
        impl<T: Clone + Debug + Default + PartialEq> $name<T> {
            pub fn map<U: Clone + Debug + Default + PartialEq>(self, f: impl Fn(T) -> U) -> $name<U> {
                $name { $a: f(self.$a), $b: f(self.$b) }
            }
        }
        impl $name<Pixels> {
            pub fn scale(self, factor: f32) -> $name<ScaledPixels> { self.map(|v| v.scale(factor)) }
        }
    )*};
}
pair!(Point x y  Size width height);
impl Point<Pixels> {
    pub fn magnitude(&self) -> f64 {
        f64::from((self.x.0.powi(2) + self.y.0.powi(2)).sqrt())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Bounds<T: Clone + Debug + Default + PartialEq> {
    pub origin: Point<T>,
    pub size: Size<T>,
}
impl<T> Bounds<T>
where
    T: Copy + Debug + Default + PartialEq + PartialOrd + Add<Output = T> + Sub<Output = T>,
{
    pub const fn new(origin: Point<T>, size: Size<T>) -> Self {
        Self { origin, size }
    }
    pub fn left(&self) -> T {
        self.origin.x
    }
    pub fn top(&self) -> T {
        self.origin.y
    }
    pub fn right(&self) -> T {
        self.origin.x + self.size.width
    }
    pub fn bottom(&self) -> T {
        self.origin.y + self.size.height
    }
    pub fn contains(&self, p: &Point<T>) -> bool {
        p.x >= self.left() && p.x < self.right() && p.y >= self.top() && p.y < self.bottom()
    }
    pub fn intersect(&self, o: &Self) -> Self {
        let max = |a: T, b: T| if a > b { a } else { b };
        let min = |a: T, b: T| if a < b { a } else { b };
        let (x, y) = (max(self.left(), o.left()), max(self.top(), o.top()));
        let (r, b) = (min(self.right(), o.right()), min(self.bottom(), o.bottom()));
        let zero = T::default();
        Self::new(
            point(x, y),
            size(
                if r > x { r - x } else { zero },
                if b > y { b - y } else { zero },
            ),
        )
    }
    pub fn is_empty(&self) -> bool {
        self.size.width <= T::default() || self.size.height <= T::default()
    }
}
impl Bounds<Pixels> {
    pub fn centered(_display: Option<()>, size: Size<Pixels>, _cx: &crate::App) -> Self {
        // Wayland places windows; there is nothing to centre against.
        Self::new(Point::default(), size)
    }
    pub fn center(&self) -> Point<Pixels> {
        point(
            self.origin.x + self.size.width / 2.0,
            self.origin.y + self.size.height / 2.0,
        )
    }
    pub fn scale(&self, factor: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: self.origin.scale(factor),
            size: self.size.scale(factor),
        }
    }
    pub(crate) fn from_rect([x, y, w, h]: [f32; 4]) -> Self {
        Self::new(point(px(x), px(y)), size(px(w), px(h)))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Corners<T: Clone + Debug + Default + PartialEq> {
    pub top_left: T,
    pub top_right: T,
    pub bottom_right: T,
    pub bottom_left: T,
}
impl<T: Copy + Debug + Default + PartialEq> Corners<T> {
    pub fn all(value: T) -> Self {
        Self {
            top_left: value,
            top_right: value,
            bottom_right: value,
            bottom_left: value,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edges<T: Clone + Debug + Default + PartialEq> {
    pub top: T,
    pub right: T,
    pub bottom: T,
    pub left: T,
}
impl<T: Copy + Debug + Default + PartialEq> Edges<T> {
    pub fn all(value: T) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }
}
