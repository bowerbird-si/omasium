//! The part of GPUI's utility-class styling the shell uses, kept as plain optional fields.
use crate::{Background, BoxShadow, Hsla, Length, Pixels, SharedString, px, relative};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorStyle {
    #[default]
    Arrow,
    IBeam,
    Crosshair,
    ClosedHand,
    OpenHand,
    PointingHand,
    ResizeLeft,
    ResizeRight,
    ResizeLeftRight,
    ResizeUp,
    ResizeDown,
    ResizeUpDown,
    ResizeUpLeftDownRight,
    ResizeUpRightDownLeft,
    ResizeColumn,
    ResizeRow,
    IBeamCursorForVerticalLayout,
    OperationNotAllowed,
    DragLink,
    DragCopy,
    ContextualMenu,
    None,
}
impl CursorStyle {
    pub(crate) fn rune(self) -> rune::Cursor {
        use rune::Cursor as C;
        match self {
            Self::Arrow | Self::ContextualMenu | Self::None => C::Default,
            Self::IBeam | Self::IBeamCursorForVerticalLayout => C::Text,
            Self::Crosshair => C::Crosshair,
            Self::ClosedHand => C::Grabbing,
            Self::OpenHand => C::Grab,
            Self::PointingHand | Self::DragLink | Self::DragCopy => C::Pointer,
            Self::ResizeLeft | Self::ResizeRight | Self::ResizeLeftRight => C::ResizeEw,
            Self::ResizeUp | Self::ResizeDown | Self::ResizeUpDown => C::ResizeNs,
            Self::ResizeUpLeftDownRight => C::ResizeNwse,
            Self::ResizeUpRightDownLeft => C::ResizeNesw,
            Self::ResizeColumn => C::ResizeColumn,
            Self::ResizeRow => C::ResizeRow,
            Self::OperationNotAllowed => C::NotAllowed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct FontWeight(pub f32);
impl FontWeight {
    pub const THIN: Self = Self(100.0);
    pub const LIGHT: Self = Self(300.0);
    pub const NORMAL: Self = Self(400.0);
    pub const MEDIUM: Self = Self(500.0);
    pub const SEMIBOLD: Self = Self(600.0);
    pub const BOLD: Self = Self(700.0);
}
impl Default for FontWeight {
    fn default() -> Self {
        Self::NORMAL
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontStyle {
    #[default]
    Normal,
    Italic,
    Oblique,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UnderlineStyle {
    pub thickness: Pixels,
    pub color: Option<Hsla>,
    pub wavy: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StrikethroughStyle {
    pub thickness: Pixels,
    pub color: Option<Hsla>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HighlightStyle {
    pub color: Option<Hsla>,
    pub font_weight: Option<FontWeight>,
    pub font_style: Option<FontStyle>,
    pub background_color: Option<Hsla>,
    pub underline: Option<UnderlineStyle>,
    pub strikethrough: Option<StrikethroughStyle>,
    pub fade_out: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignItems {
    Start,
    End,
    Center,
    Baseline,
    Stretch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JustifyContent {
    Start,
    End,
    Center,
    Between,
    Around,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Hidden,
    Scroll,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextStyleRefinement {
    pub color: Option<Hsla>,
    pub size: Option<f32>,
    pub weight: Option<FontWeight>,
    pub style: Option<FontStyle>,
    pub family: Option<SharedString>,
    /// Points, or a multiple of the font size.
    pub line_height: Option<Length>,
    pub truncate: Option<bool>,
    pub nowrap: Option<bool>,
    pub line_clamp: Option<usize>,
    pub align: Option<TextAlign>,
    pub underline: Option<bool>,
    pub strikethrough: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleRefinement {
    pub flex: Option<bool>,
    pub grid: bool,
    pub hidden: bool,
    pub invisible: Option<bool>,
    pub column: Option<bool>,
    pub reverse: bool,
    pub wrap: bool,
    pub grow: Option<f32>,
    pub shrink: Option<f32>,
    pub basis: Option<Length>,
    pub align: Option<AlignItems>,
    pub align_self: Option<AlignItems>,
    pub justify: Option<JustifyContent>,
    pub gap_x: Option<Length>,
    pub gap_y: Option<Length>,
    pub width: Option<Length>,
    pub height: Option<Length>,
    pub min_width: Option<Length>,
    pub min_height: Option<Length>,
    pub max_width: Option<Length>,
    pub max_height: Option<Length>,
    /// Top, right, bottom, left.
    pub padding: [Option<Length>; 4],
    pub margin: [Option<Length>; 4],
    pub inset: [Option<Length>; 4],
    pub absolute: Option<bool>,
    pub overflow_x: Option<Overflow>,
    pub overflow_y: Option<Overflow>,
    pub bg: Option<Background>,
    pub border: [Option<f32>; 4],
    pub border_color: Option<Hsla>,
    pub border_dashed: bool,
    /// Top left, top right, bottom right, bottom left.
    pub radius: [Option<f32>; 4],
    pub shadow: Option<Vec<BoxShadow>>,
    pub opacity: Option<f32>,
    pub cursor: Option<CursorStyle>,
    pub text: TextStyleRefinement,
}
impl StyleRefinement {
    /// Takes every field `other` sets.
    pub fn refine(&mut self, other: &Self) {
        macro_rules! take { ($($($f:ident).+)*) => {$( if other.$($f).+.is_some() { self.$($f).+.clone_from(&other.$($f).+); } )*}; }
        take!(flex invisible column grow shrink basis align align_self justify gap_x gap_y width height min_width min_height max_width max_height absolute overflow_x overflow_y bg border_color shadow opacity cursor
            text.color text.size text.weight text.style text.family text.line_height text.truncate text.nowrap text.line_clamp text.align text.underline text.strikethrough);
        for i in 0..4 {
            self.padding[i] = other.padding[i].or(self.padding[i]);
            self.margin[i] = other.margin[i].or(self.margin[i]);
            self.inset[i] = other.inset[i].or(self.inset[i]);
            self.border[i] = other.border[i].or(self.border[i]);
            self.radius[i] = other.radius[i].or(self.radius[i]);
        }
        self.grid |= other.grid;
        self.hidden |= other.hidden;
        self.reverse |= other.reverse;
        self.wrap |= other.wrap;
        self.border_dashed |= other.border_dashed;
    }
}
impl Styled for StyleRefinement {
    fn style(&mut self) -> &mut StyleRefinement {
        self
    }
}

macro_rules! lengths {
    ($($name:ident => $($f:ident $([$i:literal])?),+;)*) => {$(
        fn $name(mut self, value: impl Into<Length>) -> Self {
            let value = value.into();
            $( self.style().$f$([$i])? = Some(value); )+
            self
        }
    )*};
}
macro_rules! fixed {
    ($($name:ident => { $($($f:ident).+ $([$i:literal])? = $v:expr),+ };)*) => {$(
        fn $name(mut self) -> Self {
            $( self.style().$($f).+$([$i])? = $v; )+
            self
        }
    )*};
}
const ZERO: Option<Length> = Some(Length::Px(0.0));
const FULL: Option<Length> = Some(Length::Fraction(1.0));
const AUTO: Option<Length> = Some(Length::Auto);

pub trait Styled: Sized {
    fn style(&mut self) -> &mut StyleRefinement;

    lengths! {
        w => width; h => height; size => width, height;
        min_w => min_width; min_h => min_height; max_w => max_width; max_h => max_height;
        min_size => min_width, min_height; max_size => max_width, max_height;
        p => padding[0], padding[1], padding[2], padding[3];
        px => padding[1], padding[3]; py => padding[0], padding[2];
        pt => padding[0]; pr => padding[1]; pb => padding[2]; pl => padding[3];
        m => margin[0], margin[1], margin[2], margin[3];
        mx => margin[1], margin[3]; my => margin[0], margin[2];
        mt => margin[0]; mr => margin[1]; mb => margin[2]; ml => margin[3];
        inset => inset[0], inset[1], inset[2], inset[3];
        top => inset[0]; right => inset[1]; bottom => inset[2]; left => inset[3];
        gap => gap_x, gap_y; gap_x => gap_x; gap_y => gap_y;
        flex_basis => basis;
    }
    fixed! {
        w_full => { width = FULL }; h_full => { height = FULL }; size_full => { width = FULL, height = FULL };
        w_auto => { width = AUTO }; h_auto => { height = AUTO };
        min_w_0 => { min_width = ZERO }; min_h_0 => { min_height = ZERO };
        min_w_full => { min_width = FULL }; min_h_full => { min_height = FULL };
        max_w_full => { max_width = FULL }; max_h_full => { max_height = FULL };
        inset_0 => { inset[0] = ZERO, inset[1] = ZERO, inset[2] = ZERO, inset[3] = ZERO };
        top_0 => { inset[0] = ZERO }; right_0 => { inset[1] = ZERO };
        bottom_0 => { inset[2] = ZERO }; left_0 => { inset[3] = ZERO };
        mx_auto => { margin[1] = AUTO, margin[3] = AUTO }; ml_auto => { margin[3] = AUTO }; mr_auto => { margin[1] = AUTO };
        flex => { flex = Some(true) }; block => { flex = Some(false) }; hidden => { hidden = true };
        visible => { invisible = Some(false) }; invisible => { invisible = Some(true) };
        flex_row => { column = Some(false) }; flex_col => { column = Some(true) };
        flex_row_reverse => { column = Some(false), reverse = true }; flex_col_reverse => { column = Some(true), reverse = true };
        flex_wrap => { wrap = true };
        flex_1 => { grow = Some(1.0), shrink = Some(1.0), basis = ZERO };
        flex_auto => { grow = Some(1.0), shrink = Some(1.0), basis = AUTO };
        flex_none => { grow = Some(0.0), shrink = Some(0.0) };
        flex_grow => { grow = Some(1.0) }; flex_shrink_0 => { shrink = Some(0.0) };
        items_start => { align = Some(AlignItems::Start) }; items_end => { align = Some(AlignItems::End) };
        items_center => { align = Some(AlignItems::Center) }; items_baseline => { align = Some(AlignItems::Baseline) };
        items_stretch => { align = Some(AlignItems::Stretch) };
        self_start => { align_self = Some(AlignItems::Start) }; self_end => { align_self = Some(AlignItems::End) };
        self_center => { align_self = Some(AlignItems::Center) }; self_stretch => { align_self = Some(AlignItems::Stretch) };
        justify_start => { justify = Some(JustifyContent::Start) }; justify_end => { justify = Some(JustifyContent::End) };
        justify_center => { justify = Some(JustifyContent::Center) }; justify_between => { justify = Some(JustifyContent::Between) };
        justify_around => { justify = Some(JustifyContent::Around) };
        absolute => { absolute = Some(true) }; relative => { absolute = Some(false) };
        overflow_hidden => { overflow_x = Some(Overflow::Hidden), overflow_y = Some(Overflow::Hidden) };
        overflow_x_hidden => { overflow_x = Some(Overflow::Hidden) }; overflow_y_hidden => { overflow_y = Some(Overflow::Hidden) };
        border_1 => { border[0] = Some(1.0), border[1] = Some(1.0), border[2] = Some(1.0), border[3] = Some(1.0) };
        border_2 => { border[0] = Some(2.0), border[1] = Some(2.0), border[2] = Some(2.0), border[3] = Some(2.0) };
        border_t_1 => { border[0] = Some(1.0) }; border_t_2 => { border[0] = Some(2.0) };
        border_r_1 => { border[1] = Some(1.0) }; border_r_2 => { border[1] = Some(2.0) };
        border_b_1 => { border[2] = Some(1.0) }; border_b_2 => { border[2] = Some(2.0) };
        border_l_1 => { border[3] = Some(1.0) }; border_l_2 => { border[3] = Some(2.0) };
        border_dashed => { border_dashed = true };
        rounded_full => { radius[0] = Some(9999.0), radius[1] = Some(9999.0), radius[2] = Some(9999.0), radius[3] = Some(9999.0) };
        cursor_default => { cursor = Some(CursorStyle::Arrow) }; cursor_pointer => { cursor = Some(CursorStyle::PointingHand) };
        cursor_text => { cursor = Some(CursorStyle::IBeam) }; cursor_grab => { cursor = Some(CursorStyle::OpenHand) };
        cursor_col_resize => { cursor = Some(CursorStyle::ResizeColumn) }; cursor_row_resize => { cursor = Some(CursorStyle::ResizeRow) };
        cursor_not_allowed => { cursor = Some(CursorStyle::OperationNotAllowed) };
        truncate => { text.truncate = Some(true), overflow_x = Some(Overflow::Hidden), overflow_y = Some(Overflow::Hidden) };
        whitespace_nowrap => { text.nowrap = Some(true) }; whitespace_normal => { text.nowrap = Some(false) };
        text_left => { text.align = Some(TextAlign::Left) }; text_center => { text.align = Some(TextAlign::Center) }; text_right => { text.align = Some(TextAlign::Right) };
        italic => { text.style = Some(FontStyle::Italic) }; underline => { text.underline = Some(true) }; line_through => { text.strikethrough = Some(true) };
        shadow_none => { shadow = Some(Vec::new()) };
    }

    fn cursor(mut self, cursor: CursorStyle) -> Self {
        self.style().cursor = Some(cursor);
        self
    }
    fn rounded(mut self, value: impl Into<Length>) -> Self {
        self.style().radius = [value.into().points(); 4];
        self
    }
    fn bg(mut self, fill: impl Into<Background>) -> Self {
        self.style().bg = Some(fill.into());
        self
    }
    fn border_color(mut self, color: impl Into<Hsla>) -> Self {
        self.style().border_color = Some(color.into());
        self
    }
    fn flex_shrink(mut self, by: f32) -> Self {
        self.style().shrink = Some(by);
        self
    }
    fn border(mut self, width: impl Into<Length>) -> Self {
        self.style().border = [width.into().points(); 4];
        self
    }
    fn opacity(mut self, opacity: f32) -> Self {
        self.style().opacity = Some(opacity);
        self
    }
    fn shadow(mut self, shadows: Vec<BoxShadow>) -> Self {
        self.style().shadow = Some(shadows);
        self
    }
    fn text_color(mut self, color: impl Into<Hsla>) -> Self {
        self.style().text.color = Some(color.into());
        self
    }
    fn text_size(mut self, size: impl Into<Length>) -> Self {
        self.style().text.size = size.into().points();
        self
    }
    fn font_weight(mut self, weight: FontWeight) -> Self {
        self.style().text.weight = Some(weight);
        self
    }
    fn font_family(mut self, family: impl Into<SharedString>) -> Self {
        self.style().text.family = Some(family.into());
        self
    }
    fn line_height(mut self, value: impl Into<Length>) -> Self {
        self.style().text.line_height = Some(value.into());
        self
    }
    fn line_clamp(mut self, lines: usize) -> Self {
        self.style().text.line_clamp = Some(lines);
        self
    }
}

/// The text style text elements inherit.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    pub color: Hsla,
    /// Colour while the nearest hover group is hovered.
    pub(crate) group_color: Option<Hsla>,
    pub font_family: SharedString,
    pub font_size: Pixels,
    pub font_weight: FontWeight,
    pub font_style: FontStyle,
    pub line_height: Length,
    pub(crate) nowrap: bool,
    pub(crate) truncate: bool,
    pub(crate) line_clamp: Option<usize>,
    pub(crate) align: TextAlign,
    pub(crate) underline: bool,
    pub(crate) strikethrough: bool,
}
impl Default for TextStyle {
    fn default() -> Self {
        Self {
            color: crate::black(),
            group_color: None,
            font_family: "sans-serif".into(),
            font_size: px(16.0),
            font_weight: FontWeight::NORMAL,
            font_style: FontStyle::Normal,
            line_height: relative(std::f32::consts::GOLDEN_RATIO),
            nowrap: false,
            truncate: false,
            line_clamp: None,
            align: TextAlign::Left,
            underline: false,
            strikethrough: false,
        }
    }
}
impl TextStyle {
    pub(crate) fn refined(&self, by: &TextStyleRefinement) -> Self {
        let mut s = self.clone();
        if let Some(v) = by.color {
            s.color = v;
            s.group_color = None;
        }
        macro_rules! set { ($($to:ident = $from:ident)*) => {$( if let Some(v) = by.$from.clone() { s.$to = v; } )*}; }
        set!(font_weight = weight font_style = style font_family = family line_height = line_height truncate = truncate nowrap = nowrap align = align underline = underline strikethrough = strikethrough);
        if let Some(v) = by.size {
            s.font_size = px(v);
        }
        if by.line_clamp.is_some() {
            s.line_clamp = by.line_clamp;
        }
        s
    }
}
