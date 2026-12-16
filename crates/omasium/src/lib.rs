//! Private one-tab transport between the two executables. Each new helper gets
//! a fresh socket, so a document number is meaningful only on that socket.
pub mod diagnostics;
#[cfg(target_os = "linux")]
pub mod gpu;
pub mod text_input;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::io::{self, Read, Write};

pub use text_input::{
    CompositionRangeSnapshot, EditCommand, ImeCommand, KeyInput, SelectionSnapshot, TextDrag,
    TextInputModeState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Route {
    Journal,
    Draft,
}

impl Route {
    pub fn url(self) -> &'static str {
        match self {
            Self::Journal => "omasium://journal/",
            Self::Draft => "omasium://draft/",
        }
    }

    pub fn resolve(url: &str) -> Option<Self> {
        [Self::Journal, Self::Draft]
            .into_iter()
            .find(|r| r.url() == url)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: i32,
    pub height: i32,
    pub scale: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Control {
    Navigate(Route),
    Back,
    Forward,
    Reload,
    Resize(Viewport),
    Focus(bool),
    Input(u64, Input),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Input {
    Key(KeyInput),
    Pointer {
        x: i32,
        y: i32,
        modifiers: u32,
        action: Pointer,
    },
    Ime(ImeCommand),
    Edit(EditCommand),
    Drag(TextDrag),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Pointer {
    Move,
    Leave,
    Left { up: bool, count: i32 },
    Scroll { dx: i32, dy: i32 },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub document: u64,
    pub kind: Update,
}

#[derive(Serialize, Deserialize)]
pub enum Update {
    Committed(Route),
    Title(String),
    Loading {
        busy: bool,
        back: bool,
        forward: bool,
    },
    Failed(String),
    RendererExited(i32),
    // Followed by width * height * 4 bytes, in Chromium's native BGRA order.
    Paint {
        viewport: Viewport,
        width: u32,
        height: u32,
    },
    Selection(SelectionSnapshot),
    CompositionRange(CompositionRangeSnapshot),
    TextInputState(TextInputModeState),
    ClipboardText(String),
}

impl fmt::Debug for Update {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Committed(route) => f.debug_tuple("Committed").field(route).finish(),
            Self::Title(title) => f.debug_tuple("Title").field(title).finish(),
            Self::Loading {
                busy,
                back,
                forward,
            } => f
                .debug_struct("Loading")
                .field("busy", busy)
                .field("back", back)
                .field("forward", forward)
                .finish(),
            Self::Failed(reason) => f.debug_tuple("Failed").field(reason).finish(),
            Self::RendererExited(code) => f.debug_tuple("RendererExited").field(code).finish(),
            Self::Paint {
                viewport,
                width,
                height,
            } => f
                .debug_struct("Paint")
                .field("viewport", viewport)
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::Selection(s) => f.debug_tuple("Selection").field(s).finish(),
            Self::CompositionRange(c) => f.debug_tuple("CompositionRange").field(c).finish(),
            Self::TextInputState(m) => f.debug_tuple("TextInputState").field(m).finish(),
            Self::ClipboardText(text) => f
                .debug_struct("ClipboardText")
                .field("len", &text.len())
                .finish(),
        }
    }
}

pub fn pixel_bytes(width: u32, height: u32) -> io::Result<usize> {
    match u64::from(width) * u64::from(height) {
        count @ 1..=16_777_216 => Ok(count as usize * 4),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid software frame size",
        )),
    }
}

const HEADER_LIMIT: usize = 256 * 1024;

pub fn send(mut out: impl Write, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized message",
        ));
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)
}

pub fn receive<T: DeserializeOwned>(mut input: impl Read) -> io::Result<T> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized message",
        ));
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compiled_documents_resolve() {
        for route in [Route::Journal, Route::Draft] {
            assert_eq!(Route::resolve(route.url()), Some(route));
        }
        for uri in [
            "omasium://journal/../",
            "omasium://journal.org/",
            "https://draft/",
            "file:///",
        ] {
            assert_eq!(Route::resolve(uri), None);
        }
    }

    #[test]
    fn transport_bounds_and_framing() {
        assert_eq!(pixel_bytes(3456, 2234).unwrap(), 3456 * 2234 * 4);
        assert!(pixel_bytes(u32::MAX, u32::MAX).is_err());
        assert!(pixel_bytes(0, 100).is_err());
        assert!(receive::<Event>(&u32::MAX.to_le_bytes()[..]).is_err());
        let mut bytes = vec![];
        send(&mut bytes, &Control::Back).unwrap();
        send(&mut bytes, &Control::Forward).unwrap();
        let mut read = bytes.as_slice();
        assert!(matches!(receive(&mut read).unwrap(), Control::Back));
        assert!(matches!(receive(&mut read).unwrap(), Control::Forward));
        assert!(receive::<Control>(&bytes[..5]).is_err());
    }
}
