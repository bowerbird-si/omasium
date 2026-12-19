//! Crisp pixel-aligned embedded vector SVGs (`gpui::AssetSource`), Omarchy-themed
//! hover keybind tooltips, and original-curve site favicon rendering (`Fable 5.2`).

use std::borrow::Cow;
use std::sync::Arc;

use gpui::{
    AnyElement, AnyView, App, AssetSource, BoxShadow, FontWeight, Image, ImageFormat, ImageSource,
    ObjectFit, SharedString, Svg, Window, div, img, prelude::*, px, rgb, svg,
};

use crate::Theme;

/// Embedded vector icons matching `mockups/*.html` (24×24 viewBox, stroke-width 1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    RailLeft,
    PanelRight,
    Search,
    History,
    Overview,
    Plus,
    Close,
    Lock,
    ShieldOff,
    Alert,
    Globe,
    InternalPage,
    ChevronDown,
    ChevronRight,
    ArrowLeft,
    ArrowRight,
    Reload,
    Maximize,
    Restore,
    ExternalLink,
    Bookmark,
    BookmarkFilled,
    Pin,
    Folder,
    Reader,
    Palette,
    Copy,
    VolumeOn,
    VolumeMuted,
    Keyboard,
    Download,
    Check,
    Trash,
    Workspace,
    Note,
    PrivateMask,
    Key,
    Phone,
    UsbKey,
    User,
    SplitView,
    Undo,
    Redo,
    Cut,
    Paste,
    SelectAll,
    Image,
    Code,
    Info,
    Terminal,
    Home,
    Briefcase,
    Spark,
    Music,
    Mail,
    Cart,
    Flask,
    Gamepad,
    Heart,
    Star,
    Compass,
    Crosshair,
    DockBottom,
    DockRight,
    Printer,
    Camera,
    Mic,
    Bell,
    Puzzle,
    Moon,
    Archive,
    Settings,
}

impl Icon {
    pub const ALL: &'static [Self] = &[
        Self::RailLeft,
        Self::PanelRight,
        Self::Search,
        Self::History,
        Self::Overview,
        Self::Plus,
        Self::Close,
        Self::Lock,
        Self::ShieldOff,
        Self::Alert,
        Self::Globe,
        Self::InternalPage,
        Self::ChevronDown,
        Self::ChevronRight,
        Self::ArrowLeft,
        Self::ArrowRight,
        Self::Reload,
        Self::Maximize,
        Self::Restore,
        Self::ExternalLink,
        Self::Bookmark,
        Self::BookmarkFilled,
        Self::Pin,
        Self::Folder,
        Self::Reader,
        Self::Palette,
        Self::Copy,
        Self::VolumeOn,
        Self::VolumeMuted,
        Self::Keyboard,
        Self::Download,
        Self::Check,
        Self::Trash,
        Self::Workspace,
        Self::Note,
        Self::PrivateMask,
        Self::Key,
        Self::Phone,
        Self::UsbKey,
        Self::User,
        Self::SplitView,
        Self::Undo,
        Self::Redo,
        Self::Cut,
        Self::Paste,
        Self::SelectAll,
        Self::Image,
        Self::Code,
        Self::Info,
        Self::Terminal,
        Self::Home,
        Self::Briefcase,
        Self::Spark,
        Self::Music,
        Self::Mail,
        Self::Cart,
        Self::Flask,
        Self::Gamepad,
        Self::Heart,
        Self::Star,
        Self::Compass,
        Self::Crosshair,
        Self::DockBottom,
        Self::DockRight,
        Self::Printer,
        Self::Camera,
        Self::Mic,
        Self::Bell,
        Self::Puzzle,
        Self::Moon,
        Self::Archive,
        Self::Settings,
    ];

    /// Asset key registered in [`OmasiumAssets`].
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::RailLeft => "icons/rail-left.svg",
            Self::PanelRight => "icons/panel-right.svg",
            Self::Search => "icons/search.svg",
            Self::History => "icons/history.svg",
            Self::Overview => "icons/overview.svg",
            Self::Plus => "icons/plus.svg",
            Self::Close => "icons/close.svg",
            Self::Lock => "icons/lock.svg",
            Self::ShieldOff => "icons/shield-off.svg",
            Self::Alert => "icons/alert.svg",
            Self::Globe => "icons/globe.svg",
            Self::InternalPage => "icons/internal-page.svg",
            Self::ChevronDown => "icons/chevron-down.svg",
            Self::ChevronRight => "icons/chevron-right.svg",
            Self::ArrowLeft => "icons/arrow-left.svg",
            Self::ArrowRight => "icons/arrow-right.svg",
            Self::Reload => "icons/reload.svg",
            Self::Maximize => "icons/maximize.svg",
            Self::Restore => "icons/restore.svg",
            Self::ExternalLink => "icons/external-link.svg",
            Self::Bookmark => "icons/bookmark.svg",
            Self::BookmarkFilled => "icons/bookmark-filled.svg",
            Self::Pin => "icons/pin.svg",
            Self::Folder => "icons/folder.svg",
            Self::Reader => "icons/reader.svg",
            Self::Palette => "icons/palette.svg",
            Self::Copy => "icons/copy.svg",
            Self::VolumeOn => "icons/volume-on.svg",
            Self::VolumeMuted => "icons/volume-muted.svg",
            Self::Keyboard => "icons/keyboard.svg",
            Self::Download => "icons/download.svg",
            Self::Check => "icons/check.svg",
            Self::Trash => "icons/trash.svg",
            Self::Workspace => "icons/workspace.svg",
            Self::Note => "icons/note.svg",
            Self::PrivateMask => "icons/private-mask.svg",
            Self::Key => "icons/key.svg",
            Self::Phone => "icons/phone.svg",
            Self::UsbKey => "icons/usb-key.svg",
            Self::User => "icons/user.svg",
            Self::SplitView => "icons/split-view.svg",
            Self::Undo => "icons/undo.svg",
            Self::Redo => "icons/redo.svg",
            Self::Cut => "icons/cut.svg",
            Self::Paste => "icons/paste.svg",
            Self::SelectAll => "icons/select-all.svg",
            Self::Image => "icons/image.svg",
            Self::Code => "icons/code.svg",
            Self::Info => "icons/info.svg",
            Self::Terminal => "icons/terminal.svg",
            Self::Home => "icons/home.svg",
            Self::Briefcase => "icons/briefcase.svg",
            Self::Spark => "icons/spark.svg",
            Self::Music => "icons/music.svg",
            Self::Mail => "icons/mail.svg",
            Self::Cart => "icons/cart.svg",
            Self::Flask => "icons/flask.svg",
            Self::Gamepad => "icons/gamepad.svg",
            Self::Heart => "icons/heart.svg",
            Self::Star => "icons/star.svg",
            Self::Compass => "icons/compass.svg",
            Self::Crosshair => "icons/crosshair.svg",
            Self::DockBottom => "icons/dock-bottom.svg",
            Self::DockRight => "icons/dock-right.svg",
            Self::Printer => "icons/printer.svg",
            Self::Camera => "icons/camera.svg",
            Self::Mic => "icons/mic.svg",
            Self::Bell => "icons/bell.svg",
            Self::Puzzle => "icons/puzzle.svg",
            Self::Moon => "icons/moon.svg",
            Self::Archive => "icons/archive.svg",
            Self::Settings => "icons/settings.svg",
        }
    }

    /// Embedded monochrome SVG markup rasterized into GPUI's alpha sprite atlas.
    #[must_use]
    pub const fn svg_source(self) -> &'static str {
        match self {
            Self::RailLeft => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="9" y1="4" x2="9" y2="20"/></svg>"##
            }
            Self::PanelRight => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="15" y1="4" x2="15" y2="20"/></svg>"##
            }
            Self::Search => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="6.5"/><path d="M16 16l4.2 4.2"/></svg>"##
            }
            Self::History => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.2"/><path d="M12 7.5v4.8l3.2 1.8"/></svg>"##
            }
            Self::Overview => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="7" height="7" rx="1.4"/><rect x="13.5" y="3.5" width="7" height="7" rx="1.4"/><rect x="3.5" y="13.5" width="7" height="7" rx="1.4"/><rect x="13.5" y="13.5" width="7" height="7" rx="1.4"/></svg>"##
            }
            Self::Plus => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>"##
            }
            Self::Close => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"><path d="M6.5 6.5l11 11M17.5 6.5l-11 11"/></svg>"##
            }
            Self::Lock => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7.5a4 4 0 0 1 8 0V11"/></svg>"##
            }
            Self::ShieldOff => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l7 3v5c0 4.5-3 8.2-7 10-4-1.8-7-5.5-7-10V6l7-3z"/><path d="M4 4l16 16"/></svg>"##
            }
            Self::Alert => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M10.3 4.2L2.6 17.5A2 2 0 0 0 4.3 20.5h15.4a2 2 0 0 0 1.7-3L13.7 4.2a2 2 0 0 0-3.4 0z"/><path d="M12 9.5v4.5"/><circle cx="12" cy="17" r="0.7" fill="#000"/></svg>"##
            }
            Self::Globe => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M3.8 12h16.4"/><path d="M12 3.5a12.5 12.5 0 0 1 0 17 12.5 12.5 0 0 1 0-17z"/></svg>"##
            }
            Self::InternalPage => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.2"/><circle cx="12" cy="12" r="3"/></svg>"##
            }
            Self::ChevronDown => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 9.5l5.5 5.5 5.5-5.5"/></svg>"##
            }
            Self::ChevronRight => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M9.5 6.5l5.5 5.5-5.5 5.5"/></svg>"##
            }
            Self::ArrowLeft => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12H5"/><path d="M11.5 5.5L5 12l6.5 6.5"/></svg>"##
            }
            Self::ArrowRight => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12.5 5.5L19 12l-6.5 6.5"/></svg>"##
            }
            Self::Reload => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 12a8 8 0 1 1-2.3-5.6L20 8.5"/><path d="M20 4v4.5h-4.5"/></svg>"##
            }
            Self::Maximize => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 4h5v5"/><path d="M9 20H4v-5"/><path d="M20 4l-6.5 6.5"/><path d="M4 20l6.5-6.5"/></svg>"##
            }
            Self::Restore => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 14h6v6"/><path d="M20 10h-6V4"/><path d="M14 10l6.5-6.5"/><path d="M10 14l-6.5 6.5"/></svg>"##
            }
            Self::ExternalLink => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 4h5v5"/><path d="M10 14L20 4"/><path d="M18 13.5V19a1.5 1.5 0 0 1-1.5 1.5h-11A1.5 1.5 0 0 1 4 19V7.5A1.5 1.5 0 0 1 5.5 6H11"/></svg>"##
            }
            Self::Bookmark => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 4.5h12a1 1 0 0 1 1 1V20l-7-4.5L5 20V5.5a1 1 0 0 1 1-1z"/></svg>"##
            }
            Self::BookmarkFilled => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="#000" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M6 4.5h12a1 1 0 0 1 1 1V20l-7-4.5L5 20V5.5a1 1 0 0 1 1-1z"/></svg>"##
            }
            Self::Pin => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 4.5l5 5-2 2-2-.5-4 4 .5 2.5-1.5 1.5-3.5-3.5-3 3"/><path d="M7.5 12.5l4-4-.5-2 2-2"/></svg>"##
            }
            Self::Folder => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 6.5a2 2 0 0 1 2-2h4.2l2 2.2H18.5a2 2 0 0 1 2 2V17.5a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/></svg>"##
            }
            Self::Palette => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8"><path d="M12 3a9 9 0 1 0 0 18c4 0-2-6 3-6h2a4 4 0 0 0 4-4c0-4-4-8-9-8Z"/><circle cx="7" cy="12" r="1"/><circle cx="10" cy="8" r="1"/><circle cx="15" cy="8" r="1"/></svg>"##
            }
            Self::Reader => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 5.5A2.5 2.5 0 0 1 6.5 3H12v17H6.5A2.5 2.5 0 0 0 4 21z"/><path d="M20 5.5A2.5 2.5 0 0 0 17.5 3H12v17h5.5A2.5 2.5 0 0 1 20 21z"/></svg>"##
            }
            Self::Copy => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4.5A1.5 1.5 0 0 1 3 13.5v-9A1.5 1.5 0 0 1 4.5 3h9A1.5 1.5 0 0 1 15 4.5V5"/></svg>"##
            }
            Self::VolumeOn => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5.5L6.5 9H3.5v6h3L11 18.5z"/><path d="M15.2 8.8a4.5 4.5 0 0 1 0 6.4"/><path d="M18 6a8.2 8.2 0 0 1 0 12"/></svg>"##
            }
            Self::VolumeMuted => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5.5L6.5 9H3.5v6h3L11 18.5z"/><path d="M15.5 9.5l5 5M20.5 9.5l-5 5"/></svg>"##
            }
            Self::Keyboard => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="5.5" width="19" height="13" rx="2.2"/><path d="M6.5 9.5h1M10.5 9.5h1M14.5 9.5h1M17.5 9.5h.5M6.5 13h1M10.5 13h1M14.5 13h1M8 15.8h8"/></svg>"##
            }
            Self::Download => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4.5v10.5"/><path d="M7.5 11.5L12 16l4.5-4.5"/><path d="M4.5 19.5h15"/></svg>"##
            }
            Self::Check => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.5l4.5 4.5L19 7.5"/></svg>"##
            }
            Self::Trash => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4.5 6.5h15"/><path d="M9.5 6.5V4.8A1.3 1.3 0 0 1 10.8 3.5h2.4a1.3 1.3 0 0 1 1.3 1.3v1.7"/><path d="M6.5 6.5l.8 12.2a1.8 1.8 0 0 0 1.8 1.8h5.8a1.8 1.8 0 0 0 1.8-1.8l.8-12.2"/></svg>"##
            }
            Self::Workspace => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4L3.5 8.5 12 13l8.5-4.5L12 4z"/><path d="M3.5 12.5L12 17l8.5-4.5"/><path d="M3.5 16.5L12 21l8.5-4.5"/></svg>"##
            }
            Self::Note => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4.5" y="3.5" width="15" height="17" rx="2"/><path d="M8.5 8.5h7M8.5 12.5h7M8.5 16.5h4.5"/></svg>"##
            }
            Self::PrivateMask => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 10.5c3.5-2 14.5-2 18 0"/><path d="M6.5 10.5l1.3-5.2a1.4 1.4 0 0 1 1.7-1l2.5.8 2.5-.8a1.4 1.4 0 0 1 1.7 1l1.3 5.2"/><circle cx="8.5" cy="15.5" r="2.6"/><circle cx="15.5" cy="15.5" r="2.6"/><path d="M11.1 15.5h1.8"/></svg>"##
            }
            Self::Key => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="8.2" cy="14.2" r="4.2"/><path d="M11.4 11.2L20 3.8"/><path d="M17.2 6.2l2.3 2.3"/><path d="M14.6 8.5l2 2"/></svg>"##
            }
            Self::Phone => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="6.5" y="2.8" width="11" height="18.4" rx="2.2"/><line x1="10.5" y1="17.8" x2="13.5" y2="17.8"/></svg>"##
            }
            Self::UsbKey => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="8" width="11.5" height="8" rx="1.8"/><path d="M15.5 9.6H20v4.8h-4.5"/><circle cx="9.6" cy="12" r="1.4"/></svg>"##
            }
            Self::User => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8.2" r="3.6"/><path d="M5 19.5a7 7 0 0 1 14 0"/></svg>"##
            }
            Self::SplitView => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="12" y1="4" x2="12" y2="20"/></svg>"##
            }
            Self::Undo => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 7H4v5"/><path d="M4 12a8 8 0 0 1 14.5-3.5L20 10.5"/><path d="M20 14a8 8 0 0 1-11.5 5"/></svg>"##
            }
            Self::Redo => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 7h5v5"/><path d="M20 12a8 8 0 0 0-14.5-3.5L4 10.5"/><path d="M4 14a8 8 0 0 0 11.5 5"/></svg>"##
            }
            Self::Cut => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="6.5" cy="7" r="2.5"/><circle cx="6.5" cy="17" r="2.5"/><path d="M8.6 8.6L19.5 19"/><path d="M8.6 15.4L19.5 5"/></svg>"##
            }
            Self::Paste => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="8" y="3" width="8" height="3.5" rx="1"/><path d="M8 4.8H6a2 2 0 0 0-2 2V19a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V6.8a2 2 0 0 0-2-2h-2"/></svg>"##
            }
            Self::SelectAll => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7V5a1 1 0 0 1 1-1h2M17 4h2a1 1 0 0 1 1 1v2M20 17v2a1 1 0 0 1-1 1h-2M7 20H5a1 1 0 0 1-1-1v-2"/><rect x="8" y="8" width="8" height="8" rx="1"/></svg>"##
            }
            Self::Image => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4.5" width="17" height="15" rx="2"/><circle cx="8.8" cy="9.5" r="1.5"/><path d="M20.5 15.5l-4.5-4.5-6.5 6.5"/></svg>"##
            }
            Self::Code => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8.5 7.5L4 12l4.5 4.5"/><path d="M15.5 7.5L20 12l-4.5 4.5"/><path d="M13.5 5.5l-3 13"/></svg>"##
            }
            Self::Info => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M12 11v5"/><circle cx="12" cy="8" r="0.7" fill="#000"/></svg>"##
            }
            Self::Terminal => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4.5" width="18" height="15" rx="2"/><path d="M7.5 10l3 2.5-3 2.5"/><path d="M12.5 15h4"/></svg>"##
            }
            Self::Home => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 10.5L12 3.5l8.5 7"/><path d="M5.5 9.2V19.5a1 1 0 0 0 1 1h11a1 1 0 0 0 1-1V9.2"/><path d="M9.5 20.5v-6h5v6"/></svg>"##
            }
            Self::Briefcase => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="7.5" width="17" height="12.5" rx="2"/><path d="M8.5 7.5V5.5a1.5 1.5 0 0 1 1.5-1.5h4a1.5 1.5 0 0 1 1.5 1.5v2"/><path d="M3.5 13h17"/></svg>"##
            }
            Self::Spark => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l2.2 6.8L21 12l-6.8 2.2L12 21l-2.2-6.8L3 12l6.8-2.2L12 3z"/></svg>"##
            }
            Self::Music => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 17.5V6.5l10-2v11"/><circle cx="6.5" cy="17.5" r="2.5"/><circle cx="16.5" cy="15.5" r="2.5"/></svg>"##
            }
            Self::Mail => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="5.5" width="17" height="13" rx="2"/><path d="M4.2 6.5L12 12.8l7.8-6.3"/></svg>"##
            }
            Self::Cart => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 5h2.5l2 10.5h10.5l2-7.5H7"/><circle cx="9.5" cy="19" r="1.4"/><circle cx="17" cy="19" r="1.4"/></svg>"##
            }
            Self::Flask => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 3.5h6"/><path d="M10 3.5v5.8L5 18.5a1.5 1.5 0 0 0 1.3 2.2h11.4a1.5 1.5 0 0 0 1.3-2.2L14 9.3V3.5"/><path d="M7.5 14.5h9"/></svg>"##
            }
            Self::Gamepad => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="7" width="18" height="11" rx="4"/><path d="M7.5 12.5h4M9.5 10.5v4"/><circle cx="15.5" cy="11.5" r="0.8" fill="#000"/><circle cx="17.5" cy="13.5" r="0.8" fill="#000"/></svg>"##
            }
            Self::Heart => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20s-7.5-4.8-8.8-9.3A4.8 4.8 0 0 1 12 6.8a4.8 4.8 0 0 1 8.8 3.9C19.5 15.2 12 20 12 20z"/></svg>"##
            }
            Self::Star => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.5l2.6 5.4 6 .9-4.3 4.2 1 6-5.3-2.8-5.3 2.8 1-6-4.3-4.2 6-.9L12 3.5z"/></svg>"##
            }
            Self::Compass => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><polygon points="15.5 8.5 13.5 13.5 8.5 15.5 10.5 10.5 15.5 8.5"/></svg>"##
            }
            Self::Crosshair => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 9V5a1 1 0 0 1 1-1h4"/><path d="M15 4h4a1 1 0 0 1 1 1v4"/><path d="M4 15v4a1 1 0 0 0 1 1h4"/><path d="M12 12l7.5 2.8-3.4 1.3-1.3 3.4L12 12z"/></svg>"##
            }
            Self::DockBottom => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="3" y1="14" x2="21" y2="14"/></svg>"##
            }
            Self::DockRight => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"/><line x1="14" y1="4" x2="14" y2="20"/></svg>"##
            }
            Self::Printer => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M7 9V4h10v5"/><rect x="4" y="9" width="16" height="8" rx="2"/><path d="M7 14h10v6H7z"/></svg>"##
            }
            Self::Camera => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="7" width="13" height="10" rx="2"/><path d="M16 10l5-2.5v9L16 14z"/></svg>"##
            }
            Self::Mic => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="3.5" width="6" height="10.5" rx="3"/><path d="M5.5 11.5a6.5 6.5 0 0 0 13 0"/><path d="M12 18v3"/><path d="M8.5 21h7"/></svg>"##
            }
            Self::Bell => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 9a6 6 0 0 1 12 0c0 5 2 6.5 2 6.5H4S6 14 6 9z"/><path d="M9.5 19a2.5 2.5 0 0 0 5 0"/></svg>"##
            }
            Self::Puzzle => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M19.4 12.9a2.1 2.1 0 0 0 0-3.8V6.5a1.5 1.5 0 0 0-1.5-1.5h-2.6a2.1 2.1 0 0 0-3.8 0H8.5A1.5 1.5 0 0 0 7 6.5v2.6a2.1 2.1 0 0 1 0 3.8v2.6A1.5 1.5 0 0 0 8.5 17h2.6a2.1 2.1 0 0 0 3.8 0h3a1.5 1.5 0 0 0 1.5-1.5z"/></svg>"##
            }
            Self::Moon => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20.5 14.2A8.5 8.5 0 1 1 9.8 3.5a6.8 6.8 0 0 0 10.7 10.7z"/></svg>"##
            }
            Self::Archive => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="4.5" rx="1.2"/><path d="M5 8.5v10a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5v-10"/><path d="M10 13h4"/></svg>"##
            }
            Self::Settings => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><line x1="4" y1="6.5" x2="20" y2="6.5"/><circle cx="9" cy="6.5" r="2.2" fill="none"/><line x1="4" y1="12" x2="20" y2="12"/><circle cx="15" cy="12" r="2.2" fill="none"/><line x1="4" y1="17.5" x2="20" y2="17.5"/><circle cx="10" cy="17.5" r="2.2" fill="none"/></svg>"##
            }
        }
    }
}

/// Curated monochrome workspace icon entry (persisted by stable `key` slug).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceIconChoice {
    pub key: &'static str,
    pub label: &'static str,
    pub icon: Icon,
}

/// 18 curated Omarchy workspace icons (6×3 picker grid).
pub const WORKSPACE_ICONS: &[WorkspaceIconChoice] = &[
    WorkspaceIconChoice {
        key: "layers",
        label: "Default",
        icon: Icon::Workspace,
    },
    WorkspaceIconChoice {
        key: "home",
        label: "Home",
        icon: Icon::Home,
    },
    WorkspaceIconChoice {
        key: "briefcase",
        label: "Work",
        icon: Icon::Briefcase,
    },
    WorkspaceIconChoice {
        key: "code",
        label: "Code",
        icon: Icon::Code,
    },
    WorkspaceIconChoice {
        key: "terminal",
        label: "Terminal",
        icon: Icon::Terminal,
    },
    WorkspaceIconChoice {
        key: "book",
        label: "Reading",
        icon: Icon::Reader,
    },
    WorkspaceIconChoice {
        key: "globe",
        label: "Research",
        icon: Icon::Globe,
    },
    WorkspaceIconChoice {
        key: "note",
        label: "Notes",
        icon: Icon::Note,
    },
    WorkspaceIconChoice {
        key: "folder",
        label: "Projects",
        icon: Icon::Folder,
    },
    WorkspaceIconChoice {
        key: "spark",
        label: "AI / Lab",
        icon: Icon::Spark,
    },
    WorkspaceIconChoice {
        key: "music",
        label: "Media",
        icon: Icon::Music,
    },
    WorkspaceIconChoice {
        key: "mail",
        label: "Inbox",
        icon: Icon::Mail,
    },
    WorkspaceIconChoice {
        key: "cart",
        label: "Shopping",
        icon: Icon::Cart,
    },
    WorkspaceIconChoice {
        key: "flask",
        label: "Experiments",
        icon: Icon::Flask,
    },
    WorkspaceIconChoice {
        key: "gamepad",
        label: "Games",
        icon: Icon::Gamepad,
    },
    WorkspaceIconChoice {
        key: "heart",
        label: "Personal",
        icon: Icon::Heart,
    },
    WorkspaceIconChoice {
        key: "star",
        label: "Favorites",
        icon: Icon::Star,
    },
    WorkspaceIconChoice {
        key: "compass",
        label: "Explore",
        icon: Icon::Compass,
    },
];

/// Resolve a workspace icon slug (`Option<&str>`) to its embedded [`Icon`], defaulting to [`Icon::Workspace`].
#[must_use]
pub fn workspace_icon(key: Option<&str>) -> Icon {
    let Some(slug) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Icon::Workspace;
    };
    WORKSPACE_ICONS
        .iter()
        .find(|choice| choice.key.eq_ignore_ascii_case(slug))
        .map_or(Icon::Workspace, |choice| choice.icon)
}

/// GPUI [`AssetSource`] serving Omasium's embedded crisp vector SVGs from memory.
#[derive(Clone, Copy, Debug, Default)]
pub struct OmasiumAssets;

impl AssetSource for OmasiumAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        for &icon in Icon::ALL {
            if icon.path() == path {
                return Ok(Some(Cow::Borrowed(icon.svg_source().as_bytes())));
            }
        }
        Ok(None)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let prefix = if path.is_empty() || path == "/" {
            ""
        } else {
            path
        };
        Ok(Icon::ALL
            .iter()
            .filter(|icon| icon.path().starts_with(prefix))
            .map(|icon| SharedString::from(icon.path()))
            .collect())
    }
}

/// Build a pixel-aligned, optically centered vector [`Svg`] tinted with `color`.
#[must_use]
pub fn icon_svg(icon: Icon, size_px: f32, color: u32) -> Svg {
    svg()
        .path(icon.path())
        .size(px(size_px))
        .flex_none()
        .text_color(rgb(color))
}

/// Omarchy-themed hover tooltip displaying an action label and optional spaced keybind.
struct KeybindTooltipView {
    label: SharedString,
    shortcut: Option<SharedString>,
    bg: u32,
    border: u32,
    hairline: u32,
    key_bg: u32,
    fg: u32,
    muted: u32,
    font_sans: SharedString,
    font_mono: SharedString,
    text_meta: f32,
    shadow: Vec<BoxShadow>,
}

impl Render for KeybindTooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let text_meta = self.text_meta;
        let key_bg = self.key_bg;
        let hairline = self.hairline;
        let muted = self.muted;
        let font_mono = self.font_mono.clone();

        div()
            .mt(px(6.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(rgb(self.bg))
            .border_1()
            .border_color(rgb(self.border))
            .shadow(self.shadow.clone())
            .font_family(self.font_sans.clone())
            .text_size(px(text_meta))
            .text_color(rgb(self.fg))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(self.label.clone()),
            )
            .when_some(self.shortcut.clone(), |el, shortcut| {
                el.child(
                    div()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(rgb(key_bg))
                        .border_1()
                        .border_color(rgb(hairline))
                        .font_family(font_mono)
                        .text_size(px((text_meta - 0.5).max(10.)))
                        .text_color(rgb(muted))
                        .child(shortcut),
                )
            })
    }
}

/// Construct a GPUI `.tooltip(...)` closure showing an Omarchy-styled label and optional shortcut.
pub fn keybind_tooltip(
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
    theme: &Theme,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    let shortcut = shortcut.map(SharedString::from);
    let bg = theme.field;
    let border = theme.border;
    let hairline = theme.hairline;
    let key_bg = theme.wash;
    let fg = theme.foreground;
    let muted = theme.muted;
    let font_sans = theme.font_sans.clone();
    let font_mono = theme.font_mono.clone();
    let text_meta = theme.text_meta();
    let shadow = theme.card_shadow();

    move |_window, cx| {
        cx.new(|_| KeybindTooltipView {
            label: label.clone(),
            shortcut: shortcut.clone(),
            bg,
            border,
            hairline,
            key_bg,
            fg,
            muted,
            font_sans: font_sans.clone(),
            font_mono: font_mono.clone(),
            text_meta,
            shadow: shadow.clone(),
        })
        .into()
    }
}

/// Maximum accepted raw favicon payload size (64 KiB).
pub const MAX_FAVICON_BYTES: usize = 65_536;

/// Decode a bounded raster/SVG favicon payload into a GPUI [`Image`] suitable for
/// `ObjectFit::Contain` rendering with original silhouette curves intact.
#[must_use]
pub fn decode_favicon_image(mime_type: &str, bytes: &[u8]) -> Option<Arc<Image>> {
    if bytes.is_empty() || bytes.len() > MAX_FAVICON_BYTES {
        return None;
    }
    let format = detect_image_format(mime_type, bytes)?;
    Some(Arc::new(Image::from_bytes(format, bytes.to_vec())))
}

pub(crate) fn detect_image_format(mime_type: &str, bytes: &[u8]) -> Option<ImageFormat> {
    let mime = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => return Some(ImageFormat::Png),
        "image/webp" => return Some(ImageFormat::Webp),
        "image/jpeg" | "image/jpg" => return Some(ImageFormat::Jpeg),
        "image/x-icon" | "image/vnd.microsoft.icon" | "image/ico" => {
            return Some(ImageFormat::Ico);
        }
        "image/gif" => return Some(ImageFormat::Gif),
        "image/bmp" => return Some(ImageFormat::Bmp),
        "image/svg+xml" => return Some(ImageFormat::Svg),
        _ => {}
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        Some(ImageFormat::Ico)
    } else if bytes.starts_with(b"GIF8") {
        Some(ImageFormat::Gif)
    } else if bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        Some(ImageFormat::Svg)
    } else {
        None
    }
}

/// Render a real site favicon at `size_px × size_px` (`ObjectFit::Contain`),
/// strictly preserving every favicon's original silhouette and curves (zero
/// forced circular/squircle mask or tile border), or a crisp SVG fallback.
#[must_use]
pub fn render_site_favicon(
    favicon: Option<&Arc<Image>>,
    url: &str,
    size_px: f32,
    fallback_color: u32,
    is_private: bool,
) -> AnyElement {
    if let Some(image) = favicon {
        return img(ImageSource::Image(Arc::clone(image)))
            .w(px(size_px))
            .h(px(size_px))
            .flex_none()
            .object_fit(ObjectFit::Contain)
            .into_any_element();
    }
    let fallback_icon = if is_private {
        Icon::PrivateMask
    } else if url.starts_with("omasium://") {
        Icon::InternalPage
    } else {
        Icon::Globe
    };
    icon_svg(fallback_icon, size_px, fallback_color).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_asset_loads_non_empty_valid_svg() {
        let assets = OmasiumAssets;
        let listed = assets.list("icons/").unwrap();
        assert_eq!(listed.len(), Icon::ALL.len());
        for &icon in Icon::ALL {
            let bytes = assets
                .load(icon.path())
                .unwrap()
                .expect("embedded svg must exist");
            let text = std::str::from_utf8(&bytes).expect("utf-8 svg");
            assert!(text.starts_with("<svg "), "invalid svg for {icon:?}");
            assert!(text.contains("viewBox=\"0 0 24 24\""));
            assert!(text.ends_with("</svg>"));
        }
        assert!(assets.load("icons/nonexistent.svg").unwrap().is_none());
    }

    #[test]
    fn decode_favicon_image_enforces_size_limit_and_detects_formats() {
        assert!(decode_favicon_image("image/png", &[]).is_none());
        let oversized = vec![0u8; MAX_FAVICON_BYTES + 1];
        assert!(decode_favicon_image("image/png", &oversized).is_none());

        let png_header = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let decoded = decode_favicon_image("", png_header).expect("png detected by magic");
        assert_eq!(decoded.format(), ImageFormat::Png);

        let ico_header = [0x00, 0x00, 0x01, 0x00, 0x01, 0x00];
        let decoded_ico =
            decode_favicon_image("image/x-icon", &ico_header).expect("ico detected by mime");
        assert_eq!(decoded_ico.format(), ImageFormat::Ico);
    }

    #[test]
    fn workspace_icon_catalog_has_unique_slugs_and_resolves_cleanly() {
        let mut keys = std::collections::BTreeSet::new();
        assert_eq!(WORKSPACE_ICONS.len(), 18);
        for choice in WORKSPACE_ICONS {
            assert!(!choice.key.is_empty());
            assert!(keys.insert(choice.key), "duplicate key {}", choice.key);
            assert_eq!(workspace_icon(Some(choice.key)), choice.icon);
        }
        assert_eq!(workspace_icon(None), Icon::Workspace);
        assert_eq!(workspace_icon(Some("unknown-slug")), Icon::Workspace);
    }
}
