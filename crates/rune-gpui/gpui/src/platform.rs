//! What GPUI's platform layer hands around: windows options, clipboard, images, prompts, input.
use std::borrow::Cow;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use futures::channel::oneshot;

use crate::*;

#[derive(Clone, Debug, PartialEq)]
pub enum WindowBounds {
    Windowed(Bounds<Pixels>),
    Maximized(Bounds<Pixels>),
    Fullscreen(Bounds<Pixels>),
}
impl WindowBounds {
    pub(crate) fn size(&self) -> Size<Pixels> {
        match self {
            Self::Windowed(b) | Self::Maximized(b) | Self::Fullscreen(b) => b.size,
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct TitlebarOptions {
    pub title: Option<SharedString>,
}
#[derive(Clone, Debug)]
pub struct WindowOptions {
    pub window_bounds: Option<WindowBounds>,
    pub titlebar: Option<TitlebarOptions>,
    pub window_min_size: Option<Size<Pixels>>,
    pub app_id: Option<String>,
    pub focus: bool,
    pub show: bool,
}
impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            window_bounds: None,
            titlebar: None,
            window_min_size: None,
            app_id: None,
            focus: true,
            show: true,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowVisibility {
    Visible,
    Hidden,
}
#[derive(Clone, Debug, Default)]
pub struct GpuSpecs {
    pub is_software_emulated: bool,
    pub device_name: String,
    pub driver_name: String,
    pub driver_info: String,
}

pub struct PathPromptOptions {
    pub files: bool,
    pub directories: bool,
    pub multiple: bool,
    pub prompt: Option<SharedString>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptLevel {
    Info,
    Warning,
    Critical,
}
#[derive(Clone, Debug, PartialEq)]
pub enum PromptButton {
    Ok(SharedString),
    Cancel(SharedString),
    Other(SharedString),
}
impl PromptButton {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self::Other(label.into())
    }
    pub fn ok(label: impl Into<SharedString>) -> Self {
        Self::Ok(label.into())
    }
    pub fn cancel(label: impl Into<SharedString>) -> Self {
        Self::Cancel(label.into())
    }
    pub fn is_cancel(&self) -> bool {
        matches!(self, Self::Cancel(_))
    }
    pub fn label(&self) -> &SharedString {
        match self {
            Self::Ok(l) | Self::Cancel(l) | Self::Other(l) => l,
        }
    }
}
impl From<&str> for PromptButton {
    fn from(label: &str) -> Self {
        match label.to_lowercase().as_str() {
            "ok" => Self::Ok("OK".into()),
            "cancel" => Self::Cancel("Cancel".into()),
            _ => Self::Other(label.to_owned().into()),
        }
    }
}
/// Emitted by a prompt's view with the index of the button chosen.
pub struct PromptResponse(pub usize);
pub struct PromptHandle(pub(crate) oneshot::Sender<usize>);
impl PromptHandle {
    pub fn with_view<V: EventEmitter<PromptResponse> + Focusable + Render>(
        self,
        view: Entity<V>,
        window: &mut Window,
        cx: &mut App,
    ) -> RenderablePromptHandle {
        let mut answer = Some(self.0);
        let before = window.focused(cx);
        let handle = window.window_handle();
        cx.subscribe(&view, move |_, response: &PromptResponse, cx| {
            let Some(answer) = answer.take() else { return };
            let _ = answer.send(response.0);
            let _ = handle.update(cx, |_, window, cx| {
                window.prompt = None;
                window.refresh();
                if let Some(before) = &before {
                    before.focus(window, cx);
                }
            });
        })
        .detach();
        view.focus_handle(cx).focus(window, cx);
        RenderablePromptHandle(view.into())
    }
}
pub struct RenderablePromptHandle(pub(crate) AnyView);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
    Svg,
    Bmp,
    Tiff,
    Ico,
}
impl ImageFormat {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
            Self::Svg => "image/svg+xml",
            Self::Bmp => "image/bmp",
            Self::Tiff => "image/tiff",
            Self::Ico => "image/ico",
        }
    }
    pub fn from_mime_type(mime: &str) -> Option<Self> {
        [
            Self::Png,
            Self::Jpeg,
            Self::Webp,
            Self::Gif,
            Self::Svg,
            Self::Bmp,
            Self::Tiff,
            Self::Ico,
        ]
        .into_iter()
        .find(|f| f.mime_type() == mime)
    }
}
/// An encoded image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
    pub id: u64,
}
impl Image {
    pub fn format(&self) -> ImageFormat {
        self.format
    }
    pub fn from_bytes(format: ImageFormat, bytes: Vec<u8>) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Self {
            format,
            bytes,
            id: hasher.finish(),
        }
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageId(pub usize);
/// Decoded BGRA pixels, or the name of a surface the GPU registry holds.
pub struct RenderImage {
    pub id: ImageId,
    frames: Vec<image::Frame>,
}
impl RenderImage {
    pub fn new(frames: impl IntoIterator<Item = image::Frame>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: ImageId(NEXT.fetch_add(1, Relaxed) as usize),
            frames: frames.into_iter().collect(),
        }
    }
    pub fn as_bytes(&self, frame: usize) -> Option<&[u8]> {
        self.frames
            .get(frame)
            .map(|f| f.buffer().as_raw().as_slice())
    }
    pub fn size(&self, frame: usize) -> Size<Pixels> {
        self.frames.get(frame).map_or_else(Size::default, |f| {
            let (w, h) = f.buffer().dimensions();
            size(px(w as f32), px(h as f32))
        })
    }
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}
/// A window that closes drops its images without a word, and what they stood for goes with them.
impl Drop for RenderImage {
    fn drop(&mut self) {
        crate::surfaces::unregister(self.id);
    }
}
impl PartialEq for RenderImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl std::fmt::Debug for RenderImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RenderImage({})", self.id.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardString {
    pub text: String,
}
impl ClipboardString {
    pub fn text(&self) -> &String {
        &self.text
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardEntry {
    String(ClipboardString),
    Image(Image),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardItem {
    pub entries: Vec<ClipboardEntry>,
}
impl ClipboardItem {
    pub fn new_string(text: String) -> Self {
        Self {
            entries: vec![ClipboardEntry::String(ClipboardString { text })],
        }
    }
    pub fn new_image(image: &Image) -> Self {
        Self {
            entries: vec![ClipboardEntry::Image(image.clone())],
        }
    }
    pub fn text(&self) -> Option<String> {
        let mut text: Option<String> = None;
        for entry in &self.entries {
            if let ClipboardEntry::String(s) = entry {
                text.get_or_insert_default().push_str(&s.text);
            }
        }
        text
    }
    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }
    pub fn into_entries(self) -> impl Iterator<Item = ClipboardEntry> {
        self.entries.into_iter()
    }
}

/// Bundled files, by path.
pub trait AssetSource: 'static + Send + Sync {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>>;
    fn list(&self, path: &str) -> Result<Vec<SharedString>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UTF16Selection {
    pub range: Range<usize>,
    pub reversed: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Autocapitalize {
    #[default]
    None,
    Words,
    Sentences,
    Characters,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextInputAction {
    #[default]
    Unspecified,
    Enter,
    Done,
    Go,
    Next,
    Previous,
    Search,
    Send,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInputConfiguration {
    pub autocorrect: bool,
    pub autocapitalize: Autocapitalize,
    pub suggestions: bool,
    pub input_action: TextInputAction,
}

/// Text entry and composition for something that is not one of Rune's own text fields.
pub trait EntityInputHandler: 'static + Sized {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String>;
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection>;
    fn marked_text_range(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>>;
    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>);
    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>>;
    fn selection_bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        Vec::new()
    }
    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize>;
    fn set_selected_text_range(
        &mut self,
        _range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        true
    }
    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        TextInputConfiguration::default()
    }
}

/// What the window asks of its input handler, with the entity's type erased.
pub(crate) trait InputHandler {
    fn accepts_text(&self, window: &mut Window, cx: &mut App) -> bool;
    fn commit(&self, text: &str, window: &mut Window, cx: &mut App);
    /// Marks `text`; `selected` is a UTF-16 range in it.
    fn mark(&self, text: &str, selected: Option<Range<usize>>, window: &mut Window, cx: &mut App);
    fn unmark(&self, window: &mut Window, cx: &mut App);
    /// Where the caret is, in window points.
    fn caret(&self, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>>;
}
pub struct ElementInputHandler<V> {
    view: Entity<V>,
    bounds: Bounds<Pixels>,
}
impl<V: 'static> ElementInputHandler<V> {
    pub fn new(bounds: Bounds<Pixels>, view: Entity<V>) -> Self {
        Self { view, bounds }
    }
}
impl<V: EntityInputHandler> InputHandler for ElementInputHandler<V> {
    fn accepts_text(&self, window: &mut Window, cx: &mut App) -> bool {
        self.view
            .update(cx, |view, cx| view.accepts_text_input(window, cx))
    }
    fn commit(&self, text: &str, window: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| {
            view.replace_text_in_range(None, text, window, cx)
        });
    }
    fn mark(&self, text: &str, selected: Option<Range<usize>>, window: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| {
            view.replace_and_mark_text_in_range(None, text, selected, window, cx);
        });
    }
    fn unmark(&self, window: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| {
            if view.marked_text_range(window, cx).is_some() {
                // An empty composition cancels it; `unmark_text` would keep the text.
                view.replace_and_mark_text_in_range(None, "", None, window, cx);
                view.unmark_text(window, cx);
            }
        });
    }
    fn caret(&self, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        self.view.update(cx, |view, cx| {
            let selection = view.selected_text_range(true, window, cx)?;
            let head = if selection.reversed {
                selection.range.start
            } else {
                selection.range.end
            };
            view.bounds_for_range(head..head, self.bounds, window, cx)
        })
    }
}

/// How long a frame lasts on a display whose rate is not known.
pub(crate) const DEFAULT_REFRESH: Duration = Duration::from_nanos(16_666_667);
/// An app with no assets.
impl AssetSource for () {
    fn load(&self, _: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }
    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}
