//! Race-free compound event waiters (`expect_download`, `expect_popup`,
//! `expect_response`, `expect_navigation`, `expect_console`, `expect_dialog`,
//! and `wait_for_url`).
//!
//! Every waiter arms its backend event subscription **BEFORE** executing the
//! triggering action so fast or synchronous events are NEVER missed (`docs/cli.md`).

use crate::actionability::{EventSubscriptionId, PageBackend};
use crate::error::{AutomationError, CancelToken};
use crate::network::{
    ConsoleEvent, DialogEvent, DownloadEvent, NavigationEvent, PageEvent, PopupEvent,
    ResponseEvent, UrlPattern,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Options controlling race-free compound event waiters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOptions {
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            timeout_ms: 5_000,
            poll_interval_ms: 2,
        }
    }
}

/// Armed event subscription acquired BEFORE a trigger runs.
///
/// Used directly by both the Rust closure helpers (`expect_*`) and the Lua 5.4
/// runtime so the event listener is guaranteed to be active before any trigger
/// code runs (including synchronous triggers).
#[derive(Debug)]
pub struct ArmedWait {
    tab_id: String,
    sub_id: EventSubscriptionId,
    operation: String,
}

impl ArmedWait {
    /// Arm a fresh event subscription on `tab_id` BEFORE invoking any trigger.
    pub fn arm<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: impl Into<String>,
        operation: impl Into<String>,
        cancel: &CancelToken,
    ) -> Result<Self, AutomationError> {
        cancel.check()?;
        let tab_id = tab_id.into();
        let sub_id = backend.subscribe_events(&tab_id)?;
        Ok(Self {
            tab_id,
            sub_id,
            operation: operation.into(),
        })
    }

    /// Release this subscription explicitly (e.g. if the trigger itself failed).
    pub fn disarm<B: PageBackend + ?Sized>(self, backend: &mut B) {
        backend.unsubscribe_events(&self.tab_id, self.sub_id);
    }

    /// Poll buffered events once without blocking, returning the first event accepted by `extract`.
    pub fn try_poll_match<B, R, F>(
        &self,
        backend: &mut B,
        extract: &mut F,
    ) -> Result<Option<R>, AutomationError>
    where
        B: PageBackend + ?Sized,
        F: FnMut(PageEvent) -> Option<R>,
    {
        for evt in backend.poll_events_checked(&self.tab_id, self.sub_id)? {
            if let Some(matched) = extract(evt) {
                return Ok(Some(matched));
            }
        }
        Ok(None)
    }

    /// Wait until a matching event arrives on this armed subscription, respecting
    /// `cancel` and `opts.timeout_ms`. Always unsubscribes before returning.
    pub fn await_match<B, R, F>(
        self,
        backend: &mut B,
        opts: &WaitOptions,
        cancel: &CancelToken,
        mut extract: F,
    ) -> Result<R, AutomationError>
    where
        B: PageBackend + ?Sized,
        F: FnMut(PageEvent) -> Option<R>,
    {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(opts.timeout_ms);

        loop {
            if let Err(err) = cancel.check() {
                backend.unsubscribe_events(&self.tab_id, self.sub_id);
                return Err(err);
            }

            match self.try_poll_match(backend, &mut extract) {
                Ok(None) => {}
                result => {
                    backend.unsubscribe_events(&self.tab_id, self.sub_id);
                    return result.map(|value| value.expect("matched event"));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                backend.unsubscribe_events(&self.tab_id, self.sub_id);
                return Err(AutomationError::Timeout {
                    operation: self.operation,
                    failing_check: None,
                    elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    last_reason: "expected page event did not arrive before deadline".to_owned(),
                });
            }

            backend.advance_frame(&self.tab_id);
            if opts.poll_interval_ms > 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let sleep_dur = remaining.min(Duration::from_millis(opts.poll_interval_ms));
                if !sleep_dur.is_zero() {
                    std::thread::sleep(sleep_dur);
                }
            }
        }
    }
}

/// Core race-free helper: arms an event subscription on `tab_id` BEFORE calling
/// `trigger`, never retries `trigger`, and awaits the first event extracted by `extract`.
pub fn expect_event<B, T, R, Trigger, Extract>(
    backend: &mut B,
    tab_id: &str,
    operation: &str,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
    extract: Extract,
) -> Result<(T, R), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
    Extract: FnMut(PageEvent) -> Option<R>,
{
    let armed = ArmedWait::arm(backend, tab_id, operation, cancel)?;
    let trigger_res = match trigger(backend) {
        Ok(val) => val,
        Err(err) => {
            armed.disarm(backend);
            return Err(err);
        }
    };
    let event = armed.await_match(backend, opts, cancel, extract)?;
    Ok((trigger_res, event))
}

/// Race-free `expect_download`: arms listener before `trigger` and resolves [`DownloadEvent`].
pub fn expect_download<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, DownloadEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    expect_event(
        backend,
        tab_id,
        "expect_download",
        opts,
        cancel,
        trigger,
        |evt| match evt {
            PageEvent::Download(dl) => Some(dl),
            _ => None,
        },
    )
}

/// Race-free `expect_popup`: arms listener before `trigger` and resolves [`PopupEvent`].
pub fn expect_popup<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, PopupEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    expect_event(
        backend,
        tab_id,
        "expect_popup",
        opts,
        cancel,
        trigger,
        |evt| match evt {
            PageEvent::Popup(pop) => Some(pop),
            _ => None,
        },
    )
}

/// Race-free `expect_response(url_glob)`: arms listener before `trigger` and resolves
/// the first [`ResponseEvent`] whose URL matches `url_pattern`.
pub fn expect_response<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    url_pattern: &UrlPattern,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, ResponseEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    let pattern = url_pattern.clone();
    expect_event(
        backend,
        tab_id,
        &format!("expect_response({})", pattern.raw()),
        opts,
        cancel,
        trigger,
        move |evt| match evt {
            PageEvent::Response(resp) if pattern.matches(&resp.url) => Some(resp),
            _ => None,
        },
    )
}

/// Race-free `expect_navigation(url_glob)`: arms listener before `trigger` and resolves
/// the first [`NavigationEvent`] whose URL matches `url_pattern`.
pub fn expect_navigation<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    url_pattern: &UrlPattern,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, NavigationEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    let pattern = url_pattern.clone();
    expect_event(
        backend,
        tab_id,
        &format!("expect_navigation({})", pattern.raw()),
        opts,
        cancel,
        trigger,
        move |evt| match evt {
            PageEvent::Navigation(nav) if pattern.matches(&nav.url) => Some(nav),
            _ => None,
        },
    )
}

/// Race-free `expect_console`: arms listener before `trigger` and resolves the first
/// [`ConsoleEvent`] matching optional `level_filter`.
pub fn expect_console<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    level_filter: Option<&str>,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, ConsoleEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    let level = level_filter.map(|s| s.to_ascii_lowercase());
    expect_event(
        backend,
        tab_id,
        "expect_console",
        opts,
        cancel,
        trigger,
        move |evt| match evt {
            PageEvent::Console(c)
                if level
                    .as_deref()
                    .is_none_or(|l| c.level.eq_ignore_ascii_case(l)) =>
            {
                Some(c)
            }
            _ => None,
        },
    )
}

/// Race-free `expect_dialog`: arms listener before `trigger` and resolves [`DialogEvent`].
pub fn expect_dialog<B, T, Trigger>(
    backend: &mut B,
    tab_id: &str,
    opts: &WaitOptions,
    cancel: &CancelToken,
    trigger: Trigger,
) -> Result<(T, DialogEvent), AutomationError>
where
    B: PageBackend + ?Sized,
    Trigger: FnOnce(&mut B) -> Result<T, AutomationError>,
{
    expect_event(
        backend,
        tab_id,
        "expect_dialog",
        opts,
        cancel,
        trigger,
        |evt| match evt {
            PageEvent::Dialog(dlg) => Some(dlg),
            _ => None,
        },
    )
}

/// Wait until the current tab URL matches `url_pattern` (immediately succeeds if already matched).
pub fn wait_for_url<B: PageBackend + ?Sized>(
    backend: &mut B,
    tab_id: &str,
    url_pattern: &UrlPattern,
    opts: &WaitOptions,
    cancel: &CancelToken,
) -> Result<String, AutomationError> {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(opts.timeout_ms);

    loop {
        cancel.check()?;
        let meta = backend.tab_meta(tab_id)?;
        if url_pattern.matches(&meta.url) {
            return Ok(meta.url);
        }
        let now = Instant::now();
        if now >= deadline {
            let safe_current = crate::network::redact_url_origin_path(&meta.url);
            let safe_pattern = crate::network::redact_url_pattern(url_pattern.raw());
            return Err(AutomationError::Timeout {
                operation: format!("wait_for_url({safe_pattern})"),
                failing_check: None,
                elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                last_reason: format!("current URL '{safe_current}' did not match '{safe_pattern}'"),
            });
        }
        backend.advance_frame(tab_id);
        if opts.poll_interval_ms > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_dur = remaining.min(Duration::from_millis(opts.poll_interval_ms));
            if !sleep_dur.is_zero() {
                std::thread::sleep(sleep_dur);
            }
        }
    }
}
