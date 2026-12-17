//! Golden corpus verification suite for `omasium-extract` (`BWB-1494`).
//!
//! Runs every fixture under `fixtures/extract-corpus/*.html` against its paired
//! `.meta.json` contract and `.expected.md` golden snapshot with zero network
//! and zero Chromium/CEF dependencies.

use omasium_extract::{AdapterKind, Confidence, ExtractOptions, extract_html};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct FixtureMeta {
    options: ExtractOptions,
    expected_adapter: AdapterKind,
    expected_confidence: Confidence,
    min_stripped_hidden: usize,
    expected_sanitized_urls: usize,
    expected_omitted_frames: usize,
}

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("fixtures")
        .join("extract-corpus")
}

#[test]
fn golden_corpus_matches_expected_markdown_and_diagnostics() {
    let dir = corpus_dir();
    let mut html_files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed reading corpus dir {}: {e}", dir.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("html"))
        .collect();
    html_files.sort();

    assert!(
        html_files.len() >= 6,
        "expected at least 6 golden corpus fixtures, found {}",
        html_files.len()
    );

    let update_golden = std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1");

    for html_path in html_files {
        let stem = html_path
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("fixture stem");
        let meta_path = dir.join(format!("{stem}.meta.json"));
        let expected_path = dir.join(format!("{stem}.expected.md"));

        let html = fs::read_to_string(&html_path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", html_path.display()));
        let meta_json = fs::read_to_string(&meta_path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", meta_path.display()));
        let meta: FixtureMeta = serde_json::from_str(&meta_json)
            .unwrap_or_else(|e| panic!("invalid {}: {e}", meta_path.display()));

        let res = extract_html(&html, &meta.options)
            .unwrap_or_else(|e| panic!("extraction failed for {stem}: {e}"));

        assert_eq!(
            res.report.adapter, meta.expected_adapter,
            "adapter mismatch for fixture `{stem}`"
        );
        assert_eq!(
            res.report.confidence, meta.expected_confidence,
            "confidence mismatch for fixture `{stem}`"
        );
        assert!(
            res.report.stripped_hidden_nodes >= meta.min_stripped_hidden,
            "fixture `{stem}` stripped {} hidden nodes, expected >= {}",
            res.report.stripped_hidden_nodes,
            meta.min_stripped_hidden
        );
        assert_eq!(
            res.report.sanitized_urls, meta.expected_sanitized_urls,
            "sanitized URL count mismatch for fixture `{stem}`"
        );
        assert_eq!(
            res.report.omitted_cross_origin_frames.len(),
            meta.expected_omitted_frames,
            "omitted cross-origin frame count mismatch for fixture `{stem}`"
        );

        if update_golden {
            fs::write(&expected_path, &res.markdown).expect("write golden");
        } else {
            let expected = fs::read_to_string(&expected_path).unwrap_or_else(|e| {
                panic!(
                    "missing golden file {} ({e}); run with UPDATE_GOLDEN=1 to inspect",
                    expected_path.display()
                )
            });
            assert_eq!(
                res.markdown, expected,
                "golden Markdown mismatch for fixture `{stem}`"
            );
        }
    }
}
