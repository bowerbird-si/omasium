# X video and browser media implementation plan

[Current implementation, verification and remaining work](implementation-status.md)

20 December 2026 · [Release roadmap](implementation-roadmap.md) · [Compatibility results](phase-3-compat-matrix.md) · [Media design](downloads-media.md)

## Using the optional media engine

The v0.5.3 stock downloads include CEF 158. For H.264 and AAC, choose the [Magnetite CEF 160.1.0-11 build](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-11) at install time. Omasium downloads the engine separately when requested. All tabs run on this third-party Chromium build. It uses [CEF’s versioned API](https://github.com/chromiumembedded/cef/blob/master/docs/api_versioning.md) at 15800. It requires working user namespaces for the Chromium sandbox and does not install a setuid helper. The local verification step needs Python 3.11 or newer and FFmpeg with x264, VP9, AV1, Opus and AAC support.

**Before switching**, quit every Omasium window and back up your profile, including `$XDG_DATA_HOME/omasium` (usually `~/.local/share/omasium`). Chromium 160 can migrate stored data. Keep the backup for rollback. To go back to Chromium 158, use a fresh profile or the pre-upgrade backup. The Arch recipe and portable installer each remember their own choice. Other distribution packages include stock CEF.

**Arch and Omarchy.** Follow the [Arch installation instructions](../README.md#arch-linux-and-omarchy) with `OMASIUM_MEDIA_ENGINE=magnetite makepkg -si` in a fresh directory. Arch verifies both source archives against the recipe. A failed runtime or playback test stops the build. Later builds of this recipe detect the engine in the installed Arch package manifest. Use an explicit `OMASIUM_MEDIA_ENGINE=stock` or `OMASIUM_MEDIA_ENGINE=magnetite` in clean build environments without the installed package.

**Portable Linux.** Verify and extract the [official Linux archive](../README.md#portable-archive). In the extracted directory, run the following command as a regular user. The optional `--attest` flag requires an authenticated GitHub CLI. The digest checks always run.

```sh
scripts/install-user --engine magnetite --attest
~/.local/bin/omasium-local
```

To use an existing archive, add `--archive /path/to/cef_binary_..._minimal.tar.bz2`. To upgrade, repeat the archive verification and run `scripts/install-user --attest` from the new extracted release. It reads the engine choice from the installed bundle in `~/.local/opt/omasium-current` or the previous `~/.local/opt/omasium-0.4.0` installation. New installs default to stock. If verification fails, the previous selection remains active. To switch explicitly use `--engine stock` or `--engine magnetite`. Keep the old bundle and a compatible profile backup for [rollback](implementation-status.md#updates-and-profile-rollback).

For a separate directory without managed launchers, use `scripts/media-engine --download --attest --output ../omasium-0.4.2-media`. The tool creates a new directory only after checking the archive and library hashes, the CEF revision, API hash, Chromium version, startup, renderer sandbox and actual playback. It records the selected engine and measurements in the new bundle's `BUILD_MANIFEST.json`. GitHub release attestations cover the original downloads. Locally assembled packages are separate. If the OS restricts user namespaces at portable paths, use the supported distribution package and keep sandboxing enabled.

**Audio and fullscreen.** `scripts/live-smoke --moves --avc` plays a local H.264 video with an AAC tone, checks decoded samples through a silent Web Audio output, verifies advancing frames in fullscreen and checks playback after a round trip through picture-in-picture. The test runs on a private compositor. It cannot confirm speaker routing or signed-in feeds.

**Local validation.** On an ARM64 MacBook Pro running Linux, public [SpaceX](https://x.com/SpaceX/status/1960535661984817592), [NASA](https://x.com/NASA/status/2039908597748940872) and [NASA Artemis](https://x.com/NASAArtemis/status/2040231537371725888) posts returned media error 4 and zero decoded frames in the v0.3.0 release. In disposable Wayland profiles using the media build, all three started and advanced at 1280 or 1920 pixels wide. This checks playback without signing in. It does not establish support for all X posts or protected streams.

### Repeating the playback checks

From the source checkout, set `OMASIUM_TEST_BIN_DIR` to a directory containing the matching browser and CLI. The live checks start an isolated Sway compositor and a fresh profile. On an ARM64 MacBook Pro, the three posts above also continued playing after switching to another tab and back in both software and accelerated rendering tests.

```sh
export OMASIUM_TEST_BIN_DIR=/usr/bin
scripts/live-smoke --moves --avc
scripts/x-playback --public
# Optional GPU tests require an accessible DRM render node.
export OMASIUM_TEST_RENDER_DEVICE=/dev/dri/renderD128
scripts/live-smoke
scripts/x-playback --public
OMASIUM_TEST_PLAYBACK_SECONDS=1800 scripts/live-smoke --moves --avc
```

`--public` contacts X and matches each video to its post. It checks advancing time and frame counts before and after a tab switch. Inspect `report.json` in the printed directory to distinguish a login prompt, an inaccessible post, a media error or a stall. Keep this check out of routine CI. The optional GPU tests check for GPU frames with zero CPU upload in the browser log. The 30-minute test uses a local looping 640×360 H.264 clip with silent AAC audio and alternates tab and picture-in-picture transfers. Each line in `playback.jsonl` records timing, frame counters and available process measurements. The CPU sample includes the browser and its children and can exceed 100% across cores. Dropped frame counts include background intervals.

### ARM64 sustained playback on 20 December 2026

A v0.4.0 development build with Magnetite CEF 160.1.0 ran the local 640×360, 24 fps clip on an Apple M1 Pro in a private Sway compositor. The player kept its identity and unmuted state for 30 minutes, including 30 background tab switches and 30 picture-in-picture round trips. Presented frames advanced between all 339 samples, spaced about five seconds apart. Shorter stalls are possible. The audio track contained silence.

Chromium reported 689 dropped frames out of 42,912 (1.61%). Of those, 685 were counted during intervals containing a background tab switch, none during picture-in-picture intervals, two before the first measurement and two during steady playback. Process-tree CPU averaged 16.1% of one core over the one-second samples. Median proportional memory was 204 MiB and the peak was 570 MiB. This measures a local clip. The public X tests above cover shorter playback sessions.

## Original investigation

## Evidence from the distributed browser

Tested Arch `omasium-bin 1:0.2.0-1` on Asahi aarch64, Chromium 158.0.8127.108, CEF 158.0.7. The installed `libcef.so` had SHA-256 `cfd5e046b434d11b280f470962ca5934fa80fef95746b6c060b3be5ad39d45c9`. The Rust binding is version 158.1.1.

A temporary copy of the [compatibility fixture](../fixtures/compat-probe/media-webgl-pdf.html) loaded synthetic, one-second samples through the installed helper's `sites-media-child` case. FFmpeg decoded all input files independently. The same browser playback results appeared under Wayland and headless with GPU disabled.

| Input | Actual element result | Media Source Extensions support query |
| --- | --- | --- |
| H.264 Constrained Baseline level 3.0 plus AAC-LC in MP4 | Error 4, zero frames | Individual tracks rejected |
| Same H.264 track alone in MP4 | Error 4, zero frames | False for `avc1.42E01E` |
| Same AAC track alone in M4A | Error 4 during preload, offline audio decode returned `EncodingError` | False for `mp4a.40.2` |
| VP9 plus Opus in WebM | Ended after 12 frames | Both tracks supported |
| AV1 alone in MP4 | Ended after 12 frames | True for `av01.0.04M.08` |

CEF reported `DEMUXER_ERROR_NO_SUPPORTED_STREAMS` for each rejected sample. The WAV control decoded. The full Wayland probe passed its existing checks. The headless run failed its WebGL2 check with GPU disabled. These runs verified element behavior in the helper. They did not measure audible output, use hardware video decode as a pass criterion, or verify a live post.

The AV1 result rules out a blanket MP4 failure. The [Chromium media build settings](https://www.chromium.org/audio-video/) affect both advertised support and included decoders. Treat [media errors](https://developer.mozilla.org/en-US/docs/Web/API/MediaError/code) and [MSE type support](https://developer.mozilla.org/en-US/docs/Web/API/MediaSource/isTypeSupported_static) as diagnostic inputs. A successful capability query still needs a playback test.

## M1. Build a repeatable playback test

**Start immediately.** Extend [compat_probe.rs](../crates/omasium/src/bin/omasium-cef/compat_probe.rs), the HTML fixture and [scripts/compat-probe](../scripts/compat-probe). Introduce a dedicated `media-playback` case with an explicit helper path, so a release job can exercise the extracted or installed engine without rebuilding it. Keep graphics, PDF and media verdicts separate.

1. Generate deterministic synthetic color bars and a quiet sine wave locally. Use 128×72, 12 fps, one second, YUV420p and 48 kHz audio for the quick suite. Pin the fixture generator version and record hashes. Use stream copies for the single-track controls. Check the actual codec, profile and duration with `ffprobe`. Keep the fixture source and provenance reviewable.
2. Keep the quick cases above. Add H.264 High with AAC, a longer seekable clip, silent video, an AV1 plus AAC combination and intentionally truncated media. Include progressive HTTP byte ranges and fragmented MP4 appended through MSE with separate audio and video buffers. Add a WebM MSE control. Simulate a delayed segment, one recoverable interruption, unsupported type and invalid content.
3. Start video muted. Require advancing media time, decoded dimensions, multiple presented frames and an end event. Use preload and offline decode for audio, then exercise unmute with a real user gesture in the window suite. Record autoplay rejection separately. Seek into a range, pause, replay, hide and reveal, and check that time and audio stay coherent.
4. Save JSON per case with engine version, artifact hash, architecture, render mode, codec strings, supported APIs, play rejection, error code, normalized pipeline reason, presented frames, media time and result. Fail the claimed feature when positive playback fails. A stock build may pass a test that *expects* an unsupported result while still reporting that feature as unsupported.
5. Exercise the same clips in a real browser tab. Verify pixels change after playback and after resize. Run a software job for every media change and use actual GPU hardware on each release target. Keep the existing VP9, Opus, AV1, audio and PDF tests green.

**Done when** CI reproduces the v0.2.0 failures with stock CEF and can identify the exact artifact that first plays each sample. A passing WebGL or WAV check cannot mask an H.264 failure.

## M2. Identify the failure on X

**Start alongside M1.** Add a bounded, local media diagnostics view using the existing [media observer](../crates/omasium/src/bin/omasium-cef/downloads_media.rs), [live helper](../crates/omasium/src/bin/omasium-cef/live.rs) and [host protocol](../crates/omasium/src/shell/host_protocol.rs).

- Correlate events by view, document generation and player. Collect media error class, available codec and container information, MSE type or append failure, decoder initialization and playback progress. Include response status class, range support, Shield decision and tab lifecycle transitions. Use existing browser callbacks and the internal DevTools media observer where available. Mark unavailable fields unknown. A `blob:` URL by itself tells us nothing about the encoding.
- Keep a small in-memory event history for the selected ordinary tab. Drop stale results after navigation. Omit URLs, headers, query strings, page content, account and device identifiers. No automatic uploads. Offer a reviewed copy action and disable persistence in Private.
- On the same machine and network, compare at least three public X posts from different accounts in the released build, a reference browser known to play the fixture, and the candidate. Start from fresh profiles. Include feed, post detail, fullscreen, replay, scrolling between videos, mute and seek. Use a user-controlled signed-in check if public playback is unavailable. Record blocked access separately from failed playback.
- Repeat a failing case with a one-site Shield exception in the test profile, restore the setting, then compare software and accelerated rendering and foreground versus restored tabs. Change one variable at a time. Use an ordinary YouTube video and a direct known-good MP4 as controls. Keep changing sites out of deterministic pull-request checks.

| Observation | Implementation response | Regression test |
| --- | --- | --- |
| Unsupported track or rejected source buffer matches M1 | Deliver M3 and retest that post | Same tracks through progressive and MSE paths |
| A necessary request is blocked only with Shield | Minimize the fixture and correct the specific rule or resource classification | Media succeeds and unrelated blocking remains active |
| Transport failure, unexpected response or incomplete ranges | Distinguish network, site access and routing failures. Correct any application URL mutation or cancellation | Range request, redirect, expiry and retry fixtures |
| Play blocked until user gesture | Preserve user activation and show a real play action | Muted autoplay, click to unmute and denied autoplay |
| Playback stops after scroll, backgrounding or restore | Reconcile player state with RAM eligibility, visibility and resume acknowledgements | Recycled player, two tabs and suspend/resume |
| Frames decode but stop presenting | Trace compositor, frame ownership and GPU loss separately. Use the existing software recovery path | Frame progression across resize, display change and recovery |

The error UI should distinguish unsupported format, network failure, autoplay and decode failure. Offer retry for recoverable cases and an explicit action to open the **post** in another chosen browser. Never launch a second browser automatically or hand off a temporary media URL. This is a fallback until native playback passes.

## M3. Deliver a compatible engine

**Begin the feasibility build while M2 runs.** Use a pinned CEF source build as the primary experiment. The installed package already demonstrates that the system FFmpeg executable can decode the inputs while CEF rejects them.

1. Record the exact CEF and Chromium revisions, CEF API, Rust binding, distribution layout, compiler and per-target build arguments. Produce a control build and a candidate using `proprietary_codecs=true` and `ffmpeg_branding="Chrome"` where supported by that revision. Verify the resulting decoder set with M1. Keep the existing sandbox, process boundaries, WebRTC, WebGL and GPU features.
2. Review codec distribution permissions, required notices, build cost and update turnaround before publishing. If a maintained compatible distribution is available, compare its provenance, API, decoder results, supported architectures and patch cadence with the source build. A local experiment alone does not establish redistribution permission.
3. Provide a pinned engine selection in the build pipeline. Verify how `cef-dll-sys` resolves its distribution, ensure linking and staging use the same validated runtime, and key caches by engine revision, architecture, build arguments and distribution hash. Reject mismatched resources or silent replacement by the stock download. Keep a reproducible stock build.
4. Update [staging](../scripts/stage-release.sh), [release jobs](../.github/workflows/release.yml), SBOM, notices, CLI diagnostics and build manifest. Report the exact runtime and measured codec capabilities for each artifact. Exercise packaged tar, Arch, DEB, RPM and Nix outputs. Test software decoding on both architectures and hardware acceleration separately with sustained 720p and 1080p playback.
5. Rehearse updating the engine within the project's [maintenance target](../SECURITY.md). If redistribution, a platform build or timely updates remain blocked, continue shipping a maintained stock option with accurate limitations. Keep X compatibility open. Track Widevine, HEVC and protected streaming separately.

**Rollback.** Keep the previous compatible package and a tested stock-runtime build from the same supported revision. Roll back the complete engine, resources and helper together. Re-run launch, restore, M1 and input tests. Preserve profiles and disclose any lost media capability.

### Building a pinned candidate

Run these commands from the repository root on the target architecture. Use a reviewed distribution matching the pinned CEF revision, Chromium version and API. Obtain the expected digest independently from the approved builder. `identify` prints the hash of the runtime, locale packs and API headers for comparison. Recording a digest alone makes no claim about source provenance or distribution rights.

```sh
scripts/cef-runtime identify --dist "$CEF_DIST"
scripts/cef-runtime compile --dist "$CEF_DIST" --digest "$APPROVED_SHA256" --output target/codec-candidate
scripts/cef-runtime verify --dist target/codec-candidate
OMASIUM_TEST_ARCHIVES=1 scripts/stage-release.sh --version 0.4.1 --target-dir target/codec-candidate --output-dir target/codec-archives
```

The build points `cef-dll-sys` at a verified directory with the layout it expects and disables the automatic CEF download. Cargo outputs are isolated by architecture and digest. A changed copied runtime file fails the build. The candidate must play the codec samples before the output directory becomes available. Packaging checks the input digest again and repeats the media tests on the stripped binary. The existing `stage` command with prebuilt binaries remains available for compatibility experiments only.

For a control run against the stock engine, add `--stock-control` to `compile`. The control still needs successful VP9, Opus, AV1, byte range, pause, seek and replay results. Set `OMASIUM_REQUIRE_AVC=1` to enforce the full codec requirement for any build.

## M4. Sign off on playback

Release engineering records a result per package and target. The following are proposed acceptance criteria.

- The candidate plays H.264 Baseline and High with AAC through direct and MSE paths, seeks and replays, and retains VP9/Opus and AV1 support. Video-only and audio-only checks also pass.
- All selected public X videos that work in the reference browser play in the candidate with default Shield and a normal user gesture. Repeat three times on each target, including after a cold start and after switching tabs. Confirm audio, motion and fullscreen in the actual shell.
- Run a 30-minute playback session while changing tabs and windows. Record dropped frames, CPU, memory, selected decoder when observable, and stalls. Compare with the same workload on the last candidate. Explain regressions before promotion.
- A failed or inaccessible live-site run stays visible in the release matrix. Mark X fixed only after a working installed candidate has passed the live comparison. Publish the exact scope of any remaining limitation.
