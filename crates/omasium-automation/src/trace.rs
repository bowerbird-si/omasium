//! Structured automation trace bundle recorder (`TraceRecorder`) with default
//! redaction of sensitive authentication headers, cookies, and URL secrets.

use crate::actionability::ScreenshotArtifact;
use crate::error::{ActionabilityCheck, AutomationError};
use crate::network::{
    ConsoleEvent, NetworkRequest, NetworkResponse, PageErrorEvent, PageEvent, redact_headers,
    redact_url,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Current trace bundle schema version.
pub const TRACE_BUNDLE_VERSION: u32 = 1;

/// Recorded timeline entry for an automation action (click, fill, goto, expect, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceActionEntry {
    pub seq: u64,
    pub tab_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_revision: Option<u64>,
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_check: Option<ActionabilityCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Recorded screenshot metadata entry inside a trace bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceScreenshotEntry {
    pub seq: u64,
    pub tab_id: String,
    pub timestamp_ms: u64,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes_len: usize,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_file: Option<String>,
}

/// Recorded network exchange inside a trace bundle (redacted by default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceNetworkEntry {
    pub seq: u64,
    pub tab_id: String,
    pub request_id: String,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub request_headers: BTreeMap<String, String>,
    pub status: u16,
    #[serde(default)]
    pub response_headers: BTreeMap<String, String>,
    pub timing_ms: u64,
    pub from_route: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_action: Option<String>,
    pub timestamp_ms: u64,
}

/// Recorded console log or `pageerror` entry inside a trace bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceConsoleEntry {
    pub seq: u64,
    pub tab_id: String,
    pub kind: String,
    pub level: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub timestamp_ms: u64,
}

/// Chronological JSONL trace record envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum TraceRecord {
    Header {
        version: u32,
        session_id: String,
        redact_sensitive: bool,
        started_at_ms: u64,
    },
    Action(TraceActionEntry),
    Screenshot(TraceScreenshotEntry),
    Network(TraceNetworkEntry),
    Console(TraceConsoleEntry),
}

/// Complete deterministic trace bundle exportable as JSON or JSONL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceBundle {
    pub version: u32,
    pub session_id: String,
    pub redact_sensitive: bool,
    pub started_at_ms: u64,
    pub actions: Vec<TraceActionEntry>,
    pub screenshots: Vec<TraceScreenshotEntry>,
    pub network: Vec<TraceNetworkEntry>,
    pub console: Vec<TraceConsoleEntry>,
    pub timeline: Vec<TraceRecord>,
}

impl TraceBundle {
    /// Export deterministic JSON Lines (`trace.jsonl`).
    pub fn to_jsonl(&self) -> Result<String, AutomationError> {
        let mut lines = Vec::with_capacity(self.timeline.len());
        for rec in &self.timeline {
            let line = serde_json::to_string(rec)
                .map_err(|e| AutomationError::Serialization(e.to_string()))?;
            lines.push(line);
        }
        Ok(lines.join("\n"))
    }

    /// Export deterministic pretty JSON (`trace.json`).
    pub fn to_json_pretty(&self) -> Result<String, AutomationError> {
        serde_json::to_string_pretty(self)
            .map_err(|e| AutomationError::Serialization(e.to_string()))
    }
}

/// Structured trace recorder capturing actions, screenshots, console errors, and
/// network entries with sensitive-header and cookie redaction enabled by default.
#[derive(Clone, Debug)]
pub struct TraceRecorder {
    session_id: String,
    redact_sensitive: bool,
    started_at_ms: u64,
    seq: u64,
    actions: Vec<TraceActionEntry>,
    screenshots: Vec<TraceScreenshotEntry>,
    screenshot_blobs: Vec<(String, Vec<u8>)>,
    network: Vec<TraceNetworkEntry>,
    console: Vec<TraceConsoleEntry>,
    timeline: Vec<TraceRecord>,
}

impl TraceRecorder {
    /// Create a new [`TraceRecorder`] with sensitive-header/cookie redaction ENABLED by default.
    #[must_use]
    pub fn new(session_id: impl Into<String>, started_at_ms: u64) -> Self {
        let session_id = session_id.into();
        let header = TraceRecord::Header {
            version: TRACE_BUNDLE_VERSION,
            session_id: session_id.clone(),
            redact_sensitive: true,
            started_at_ms,
        };
        Self {
            session_id,
            redact_sensitive: true,
            started_at_ms,
            seq: 0,
            actions: Vec::new(),
            screenshots: Vec::new(),
            screenshot_blobs: Vec::new(),
            network: Vec::new(),
            console: Vec::new(),
            timeline: vec![header],
        }
    }

    /// Explicitly configure sensitive-header redaction (defaults to `true`).
    #[must_use]
    pub fn with_redaction(mut self, redact_sensitive: bool) -> Self {
        self.redact_sensitive = redact_sensitive;
        if let Some(TraceRecord::Header {
            redact_sensitive: flag,
            ..
        }) = self.timeline.first_mut()
        {
            *flag = redact_sensitive;
        }
        self
    }

    #[must_use]
    pub const fn redact_sensitive(&self) -> bool {
        self.redact_sensitive
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Record a completed or failed automation action.
    #[allow(clippy::too_many_arguments)]
    pub fn record_action(
        &mut self,
        tab_id: impl Into<String>,
        kind: impl Into<String>,
        locator: Option<String>,
        frame_id: Option<String>,
        document_revision: Option<u64>,
        timestamp_ms: u64,
        duration_ms: u64,
        outcome: Result<(), &AutomationError>,
    ) {
        let seq = self.next_seq();
        let (ok, failing_check, error) = match outcome {
            Ok(()) => (true, None, None),
            Err(err) => {
                let check = match err {
                    AutomationError::Timeout { failing_check, .. } => *failing_check,
                    AutomationError::ActionabilityFailed { check, .. } => Some(*check),
                    _ => None,
                };
                (false, check, Some(err.to_string()))
            }
        };
        let entry = TraceActionEntry {
            seq,
            tab_id: tab_id.into(),
            kind: kind.into(),
            locator,
            frame_id,
            document_revision,
            timestamp_ms,
            duration_ms,
            ok,
            failing_check,
            error,
        };
        self.actions.push(entry.clone());
        self.timeline.push(TraceRecord::Action(entry));
    }

    /// Record a captured screenshot artifact and its metadata.
    pub fn record_screenshot(
        &mut self,
        tab_id: impl Into<String>,
        artifact: &ScreenshotArtifact,
        timestamp_ms: u64,
    ) {
        let seq = self.next_seq();
        let ext = if artifact.mime_type == "image/jpeg" {
            "jpg"
        } else {
            "png"
        };
        let filename = format!("screenshot_{seq:04}.{ext}");
        self.screenshot_blobs
            .push((filename.clone(), artifact.bytes.clone()));
        let entry = TraceScreenshotEntry {
            seq,
            tab_id: tab_id.into(),
            timestamp_ms,
            mime_type: artifact.mime_type.clone(),
            width: artifact.width,
            height: artifact.height,
            bytes_len: artifact.bytes_len,
            sha256: artifact.sha256.clone(),
            artifact_file: Some(filename),
        };
        self.screenshots.push(entry.clone());
        self.timeline.push(TraceRecord::Screenshot(entry));
    }

    /// Record a network request/response pair (redacting sensitive headers, cookies, and
    /// URL credentials when `redact_sensitive` is enabled).
    pub fn record_network(
        &mut self,
        tab_id: impl Into<String>,
        req: &NetworkRequest,
        resp: &NetworkResponse,
        route_action: Option<String>,
    ) {
        let seq = self.next_seq();
        let (url, request_headers, response_headers) = if self.redact_sensitive {
            (
                redact_url(&req.url),
                redact_headers(&req.headers),
                redact_headers(&resp.headers),
            )
        } else {
            (req.url.clone(), req.headers.clone(), resp.headers.clone())
        };
        let entry = TraceNetworkEntry {
            seq,
            tab_id: tab_id.into(),
            request_id: req.request_id.clone(),
            method: req.method.clone(),
            url,
            request_headers,
            status: resp.status,
            response_headers,
            timing_ms: resp.timing_ms,
            from_route: resp.from_route,
            route_action,
            timestamp_ms: resp.timestamp_ms,
        };
        self.network.push(entry.clone());
        self.timeline.push(TraceRecord::Network(entry));
    }

    /// Record a console log message.
    pub fn record_console(&mut self, tab_id: impl Into<String>, evt: &ConsoleEvent) {
        let seq = self.next_seq();
        let url = evt.source_url.as_deref().map(|u| {
            if self.redact_sensitive {
                redact_url(u)
            } else {
                u.to_owned()
            }
        });
        let entry = TraceConsoleEntry {
            seq,
            tab_id: tab_id.into(),
            kind: "console".to_owned(),
            level: evt.level.clone(),
            message: evt.text.clone(),
            url,
            line: evt.line,
            timestamp_ms: evt.timestamp_ms,
        };
        self.console.push(entry.clone());
        self.timeline.push(TraceRecord::Console(entry));
    }

    /// Record an uncaught `pageerror`.
    pub fn record_pageerror(&mut self, tab_id: impl Into<String>, evt: &PageErrorEvent) {
        let seq = self.next_seq();
        let url = evt.url.as_deref().map(|u| {
            if self.redact_sensitive {
                redact_url(u)
            } else {
                u.to_owned()
            }
        });
        let entry = TraceConsoleEntry {
            seq,
            tab_id: tab_id.into(),
            kind: "pageerror".to_owned(),
            level: "error".to_owned(),
            message: evt.message.clone(),
            url,
            line: None,
            timestamp_ms: evt.timestamp_ms,
        };
        self.console.push(entry.clone());
        self.timeline.push(TraceRecord::Console(entry));
    }

    /// Ingest a [`PageEvent`] into the trace timeline where applicable.
    pub fn record_page_event(&mut self, tab_id: &str, event: &PageEvent) {
        match event {
            PageEvent::Console(c) => self.record_console(tab_id, c),
            PageEvent::Pageerror(e) => self.record_pageerror(tab_id, e),
            PageEvent::Response(r) => {
                let req = NetworkRequest {
                    request_id: r.request_id.clone(),
                    method: "GET".to_owned(),
                    url: r.url.clone(),
                    headers: BTreeMap::new(),
                    post_data: None,
                    resource_type: "fetch".to_owned(),
                    frame_id: "main".to_owned(),
                    timestamp_ms: r.timestamp_ms,
                };
                let resp = NetworkResponse {
                    request_id: r.request_id.clone(),
                    url: r.url.clone(),
                    status: r.status,
                    headers: r.headers.clone(),
                    body: r.body.as_bytes().to_vec(),
                    timing_ms: r.timing_ms,
                    from_route: r.from_route,
                    aborted_reason: r.aborted_reason.clone(),
                    timestamp_ms: r.timestamp_ms,
                };
                self.record_network(tab_id, &req, &resp, None);
            }
            _ => {}
        }
    }

    /// Snapshot the current trace into an immutable [`TraceBundle`].
    #[must_use]
    pub fn build_bundle(&self) -> TraceBundle {
        TraceBundle {
            version: TRACE_BUNDLE_VERSION,
            session_id: self.session_id.clone(),
            redact_sensitive: self.redact_sensitive,
            started_at_ms: self.started_at_ms,
            actions: self.actions.clone(),
            screenshots: self.screenshots.clone(),
            network: self.network.clone(),
            console: self.console.clone(),
            timeline: self.timeline.clone(),
        }
    }

    /// Export `trace.jsonl`, `trace.json`, and captured screenshot artifacts into `dir`.
    pub fn write_bundle(&self, dir: &Path) -> Result<TraceBundle, AutomationError> {
        fs::create_dir_all(dir)
            .map_err(|e| AutomationError::Io(format!("failed creating trace dir: {e}")))?;
        let bundle = self.build_bundle();
        let jsonl = bundle.to_jsonl()?;
        let pretty = bundle.to_json_pretty()?;
        fs::write(dir.join("trace.jsonl"), jsonl)
            .map_err(|e| AutomationError::Io(format!("failed writing trace.jsonl: {e}")))?;
        fs::write(dir.join("trace.json"), pretty)
            .map_err(|e| AutomationError::Io(format!("failed writing trace.json: {e}")))?;
        for (filename, bytes) in &self.screenshot_blobs {
            fs::write(dir.join(filename), bytes)
                .map_err(|e| AutomationError::Io(format!("failed writing {filename}: {e}")))?;
        }
        Ok(bundle)
    }
}
