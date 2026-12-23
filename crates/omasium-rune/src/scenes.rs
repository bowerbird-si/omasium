//! Headless states for `--scene`, `--snap` and `--tree`: the whole chrome, no engine, no network.
use crate::state::{Omnibox, Shell, View};
use omasium::frame_protocol::SurfaceKind;
use omasium_core::TabId;
use omasium_engine::{DocumentId, EngineEvent, NavigationCommit, NavigationKind};

type Scene = (&'static str, fn(&mut Shell));

pub static SCENES: &[Scene] = &[
    ("start", |_| {}),
    ("browsing", browsing),
    ("collapsed", |s| {
        browsing(s);
        s.toggle_rail();
    }),
    ("omnibox", |s| {
        browsing(s);
        omnibox(s, "omarchy", false);
    }),
    ("new-tab", |s| {
        browsing(s);
        omnibox(s, "", true);
    }),
    ("failed", |s| {
        browsing(s);
        if let Some(view) = s.views.get_mut(&1) {
            view.error = Some("ERR_NAME_NOT_RESOLVED".into());
        }
    }),
    ("engine-gone", |s| {
        browsing(s);
        s.engine_error = Some("The browser engine stopped.".into());
    }),
];

fn omnibox(s: &mut Shell, text: &str, new_tab: bool) {
    s.omnibox = Some(Omnibox::new(text, new_tab));
}

const TABS: [(&str, &str); 6] = [
    (
        "Wayland protocol explorer",
        "https://wayland.app/protocols/",
    ),
    (
        "Omarchy — beautiful, modern & opinionated Linux",
        "https://omarchy.org/",
    ),
    ("Rust Programming Language", "https://www.rust-lang.org/"),
    (
        "Asahi Linux: progress report",
        "https://asahilinux.org/blog/",
    ),
    (
        "Hyprland Wiki — Window rules",
        "https://wiki.hyprland.org/Configuring/Window-Rules/",
    ),
    (
        "basecamp/omarchy: Opinionated Arch/Hyprland setup",
        "https://github.com/basecamp/omarchy",
    ),
];

fn browsing(s: &mut Shell) {
    let mut first: Option<TabId> = None;
    for (document, (title, url)) in (1..).zip(TABS) {
        s.open(url, true);
        let Some(tab) = s.active() else { return };
        let (id, Some(view_id)) = (tab.id, tab.view_id) else {
            return;
        };
        first.get_or_insert(id);
        s.engine
            .push_event(EngineEvent::NavigationCommitted(NavigationCommit {
                view_id,
                document_id: DocumentId::new(document),
                url: url.into(),
                title: title.into(),
                kind: NavigationKind::Standard,
                is_main_frame: true,
                has_post_data: false,
                can_go_back: false,
                can_go_forward: false,
                http_status: Some(200),
            }));
        let view = View {
            document,
            back: document == 1,
            address: url.into(),
            ..View::default()
        };
        s.views.insert(view_id.raw(), view);
        paint(s, view_id.raw());
    }
    s.process();
    if let Some(first) = first {
        s.activate(first);
    }
}

/// A stand-in page: a light document with a header band and lines of text.
fn paint(s: &Shell, view: u64) {
    let (width, height) = (2560u32, 1640u32);
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    for (at, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (at as u32 % width, at as u32 / width);
        let column = (240..1500).contains(&x);
        let shade = match y {
            0..=119 => 0xe8,
            220..=275 if column && x < 1100 => 0x33,
            340.. if column && (y - 340) % 52 < 16 && x < 1500 - (y * 37 % 11) * 40 => 0xb8,
            _ => 0xfb,
        };
        pixel.copy_from_slice(&[shade, shade, shade, 0xff]);
    }
    s.surfaces
        .push_bgra(view, SurfaceKind::MainPage, width, height, bgra);
}
