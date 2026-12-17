//! Serve the embedded fixtures under real, distinct main-frame origins.
use cef::*;
use omasium::Route;
use std::sync::{Arc, Mutex};

wrap_app! {
    pub struct LocalApp;
    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cmd) = command_line {
                let current = CefString::from(&cmd.switch_value(Some(&"enable-features".into())))
                    .to_string();
                if !current.split(',').any(|f| f.trim() == "OverlayScrollbar") {
                    let merged = if current.trim().is_empty() {
                        "OverlayScrollbar".to_owned()
                    } else {
                        format!("{current},OverlayScrollbar")
                    };
                    cmd.append_switch_with_value(
                        Some(&"enable-features".into()),
                        Some(&merged.as_str().into()),
                    );
                }
            }
        }

        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            if let Some(registrar) = registrar {
                let standard: sys::cef_scheme_options_t = SchemeOptions::STANDARD.into();
                registrar.add_custom_scheme(Some(&"omasium".into()), standard as i32);
            }
        }
    }
}

pub fn register() -> bool {
    register_scheme_handler_factory(Some(&"omasium".into()), None, Some(&mut Pages::new())) == 1
}

pub fn route(request: &Request) -> Option<Route> {
    Route::resolve(&CefString::from(&request.url()).to_string())
}

wrap_scheme_handler_factory! {
    struct Pages;
    impl SchemeHandlerFactory {
        fn create(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
            _scheme: Option<&CefString>, request: Option<&mut Request>) -> Option<ResourceHandler> {
            let bytes: &'static [u8] = match route(request?)? {
                Route::Journal => include_bytes!("../../../../../fixtures/journal.html"),
                Route::Draft => include_bytes!("../../../../../fixtures/draft.html"),
                Route::Geometry => include_bytes!("../../../../../fixtures/geometry.html"),
                Route::Controls => include_bytes!("../../../../../fixtures/controls.html"),
                Route::Web(_) => return None,
            };
            Some(Document::new(Arc::new(Mutex::new(bytes))))
        }
    }
}

wrap_resource_handler! {
    struct Document { remaining: Arc<Mutex<&'static [u8]>> }
    impl ResourceHandler {
        fn open(&self, _unused: Option<&mut Request>, handle: Option<&mut i32>, _callback: Option<&mut Callback>) -> i32 {
            if let Some(handle) = handle { *handle = 1; }
            1
        }
        fn response_headers(&self, response: Option<&mut Response>, len: Option<&mut i64>,
            _unused: Option<&mut CefString>) {
            if let Some(response) = response {
                response.set_status(200);
                response.set_mime_type(Some(&"text/html".into()));
                response.set_charset(Some(&"utf-8".into()));
            }
            if let Some(len) = len { *len = self.remaining.lock().unwrap().len() as i64; }
        }
        fn read(&self, out: *mut u8, capacity: i32, read: Option<&mut i32>,
            _unused: Option<&mut ResourceReadCallback>) -> i32 {
            let Some(read) = read else { return 0 };
            *read = 0;
            let mut remaining = self.remaining.lock().unwrap();
            let count = remaining.len().min(capacity.max(0) as usize);
            if count == 0 || out.is_null() { return 0; }
            // SAFETY: CEF provides capacity writable bytes for this call. The
            // source is static, separate and at least count bytes long.
            unsafe { std::ptr::copy_nonoverlapping(remaining.as_ptr(), out, count); }
            *remaining = &remaining[count..];
            *read = count as i32;
            1
        }
    }
}
