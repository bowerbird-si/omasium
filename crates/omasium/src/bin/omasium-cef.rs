//! The package probe doubles as CEF's Linux subprocess executable. Keep the
//! window out of this process so a loader or initialization failure is visible.
#[cfg(target_os = "linux")]
#[path = "omasium-cef/accelerated.rs"]
mod accelerated;
#[path = "omasium-cef/accessibility.rs"]
mod accessibility;
#[path = "omasium-cef/auth_probe.rs"]
mod auth_probe;
#[path = "omasium-cef/compat_probe.rs"]
mod compat_probe;
#[path = "omasium-cef/fixture.rs"]
mod fixture;
#[path = "omasium-cef/frames.rs"]
mod frames;
#[cfg(target_os = "linux")]
#[path = "omasium-cef/gpu_ownership.rs"]
mod gpu_ownership;
#[path = "omasium-cef/input.rs"]
mod input;
#[path = "omasium-cef/live.rs"]
mod live;
#[path = "omasium-cef/pages.rs"]
mod pages;
#[path = "omasium-cef/pointer.rs"]
mod pointer;
#[path = "omasium-cef/ram_probe.rs"]
mod ram_probe;

use std::ffi::CStr;
use std::path::Path;
use std::{env, fs, ptr};

use anyhow::{Context, Result, ensure};
use cef::{CefString, ImplBinaryValue, ImplResourceBundle, sys};

// From the pinned Linux include/cef_api_versions.h and include/cef_version.h.
const API_HASH: &CStr = c"8897ebe542a667ae7611766e9f5be0d6d3d4d471";
const REVISION: &CStr = c"89004482e7003e635a6178275ac8c294c1512103";

const MAPPED_FILES: [&str; 7] = [
    "libcef.so",
    "icudtl.dat",
    "v8_context_snapshot.bin",
    "resources.pak",
    "chrome_100_percent.pak",
    "chrome_200_percent.pak",
    "locales/en-US.pak",
];

// The upstream Rust bindings omit include/cef_version_info.h.
unsafe extern "C" {
    fn cef_version_info(entry: i32) -> i32;
}

// The Linux bindings use CEF's versioned stable API. Only the exact stock
// runtime and the explicitly selected, pinned media build are qualified.
const MEDIA_REVISION: &CStr = c"2ac1e63c992fa2987abb5eb247cd9a2c794cd526";
const MEDIA_VERSION: [i32; 7] = [160, 1, 0, 160, 0, 8195, 80];
const STOCK_VERSION: [i32; 7] = [
    sys::CEF_VERSION_MAJOR,
    sys::CEF_VERSION_MINOR,
    sys::CEF_VERSION_PATCH,
    sys::CHROME_VERSION_MAJOR,
    sys::CHROME_VERSION_MINOR,
    sys::CHROME_VERSION_BUILD,
    sys::CHROME_VERSION_PATCH,
];

fn check_runtime(api: &CStr, revision: &CStr, version: [i32; 7]) -> Result<()> {
    ensure!(api == API_HASH, "libcef API hash mismatch: {api:?}");
    ensure!(
        (revision == REVISION && version == STOCK_VERSION)
            || (revision == MEDIA_REVISION && version == MEDIA_VERSION),
        "unrecognized CEF revision or Chromium build: {revision:?} {version:?}"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn rejects_mismatched_runtime_components() {
    check_runtime(API_HASH, REVISION, STOCK_VERSION).unwrap();
    check_runtime(API_HASH, MEDIA_REVISION, MEDIA_VERSION).unwrap();
    assert!(check_runtime(API_HASH, REVISION, MEDIA_VERSION).is_err());
    assert!(check_runtime(API_HASH, MEDIA_REVISION, STOCK_VERSION).is_err());
    assert!(check_runtime(c"other", MEDIA_REVISION, MEDIA_VERSION).is_err());
    let mut patched = MEDIA_VERSION;
    patched[6] += 1;
    assert!(check_runtime(API_HASH, MEDIA_REVISION, patched).is_err());
}

fn runtime_version() -> Result<String> {
    let get = |entry| -> Result<&'static CStr> {
        let hash = cef::api_hash(sys::CEF_API_VERSION_LAST, entry);
        ensure!(
            !hash.is_null(),
            "libcef rejected API {}",
            sys::CEF_API_VERSION_LAST
        );
        // SAFETY: for these entries CEF owns a static, NUL-terminated string.
        Ok(unsafe { CStr::from_ptr(hash) })
    };
    let api = get(0)?;
    let revision = get(2)?;
    // SAFETY: entries 0..=7 are the integer version fields in cef_version_info.h.
    let [a, b, c, _, w, x, y, z] = std::array::from_fn(|i| unsafe { cef_version_info(i as i32) });
    check_runtime(api, revision, [a, b, c, w, x, y, z])?;
    Ok(format!("Chromium {w}.{x}.{y}.{z} · CEF {a}.{b}.{c}"))
}

fn log_status(quiet_stdout: bool, msg: &str) {
    if quiet_stdout {
        eprintln!("{msg}");
    } else {
        println!("{msg}");
    }
}

fn check_files(dir: &Path, quiet_stdout: bool) -> Result<()> {
    for file in MAPPED_FILES.into_iter().chain([
        "libvk_swiftshader.so",
        "libvulkan.so.1",
        "vk_swiftshader_icd.json",
        "chrome-sandbox",
    ]) {
        let path = dir.join(file);
        let meta = fs::metadata(&path).with_context(|| format!("missing {}", path.display()))?;
        ensure!(
            meta.is_file() && meta.len() > 0,
            "invalid {}",
            path.display()
        );
    }
    let output = std::process::Command::new(dir.join("chrome-sandbox"))
        .arg("--get-api")
        .output()
        .context("cannot run chrome-sandbox")?;
    ensure!(
        output.status.success() && output.stdout.trim_ascii() == b"1",
        "chrome-sandbox API check failed"
    );
    log_status(quiet_stdout, "chrome-sandbox: API 1");
    Ok(())
}

// Check the actual mappings because CEF can fall back to a different scale
// or language and still return a resource.
fn check_zygote(exe: &Path, dir: &Path, quiet_stdout: bool) -> Result<()> {
    let children = fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))?;
    for pid in children.split_ascii_whitespace() {
        let child = Path::new("/proc").join(pid);
        if fs::read_link(child.join("exe")).ok().as_deref() != Some(exe) {
            continue;
        }
        let args = fs::read(child.join("cmdline"))?;
        if !args
            .split(|byte| *byte == 0)
            .any(|arg| arg == b"--type=zygote")
        {
            continue;
        }
        let maps = fs::read(child.join("maps"))?;
        for file in MAPPED_FILES {
            let path = dir.join(file);
            ensure!(
                maps.split(|byte| *byte == b'\n')
                    .any(|line| line.ends_with(path.as_os_str().as_encoded_bytes())),
                "Chromium helper did not map {}",
                path.display()
            );
        }
        log_status(
            quiet_stdout,
            "Zygote: libcef, V8 snapshot, ICU, resources, 100% and 200% packs, en-US",
        );
        return Ok(());
    }
    anyhow::bail!("no Chromium zygote running from {}", exe.display())
}

fn check_resources(quiet_stdout: bool) -> Result<()> {
    let bundle = cef::resource_bundle_get_global().context("missing CEF resource bundle")?;
    // Resource numbers change between builds even with the same stable API.
    // SAFETY: CEF is initialized and both names are static NUL-terminated strings.
    let (cancel, license_id) = unsafe {
        (
            sys::cef_id_for_pack_string_name(c"IDS_CANCEL".as_ptr()),
            sys::cef_id_for_pack_resource_name(c"IDR_CEF_LICENSE_TXT".as_ptr()),
        )
    };
    ensure!(cancel >= 0 && license_id >= 0, "missing CEF resource IDs");
    let text = CefString::from(&bundle.localized_string(cancel)).to_string();
    ensure!(text == "Cancel", "unexpected en-US translation {text:?}");
    let license = bundle
        .data_resource(license_id)
        .context("missing CEF license")?;
    ensure!(license.size() > 0, "empty CEF license");
    log_status(
        quiet_stdout,
        &format!(
            "en-US: {text}, resources.pak: {} bytes of license text",
            license.size()
        ),
    );
    Ok(())
}

fn main() -> Result<()> {
    let version = runtime_version()?;
    if env::args().nth(1).as_deref() == Some("--version") {
        println!("{version}");
        return Ok(());
    }
    let argv = cef::args::Args::new();
    let args = Some(argv.as_main_args());
    let mut app = pages::LocalApp::new();
    let code = cef::execute_process(args, Some(&mut app), ptr::null_mut());
    if code >= 0 {
        std::process::exit(code);
    }
    let mode = env::args().nth(1).context("missing helper mode")?;
    if mode == "--probe-auth" {
        return auth_probe::run(&version, args);
    }
    if mode == "--probe-compat" {
        return compat_probe::run(&version, args);
    }
    ensure!(
        matches!(
            mode.as_str(),
            "--probe"
                | "--fixture"
                | "--frames"
                | "--live"
                | "--verify-gpu-ownership"
                | "--probe-ram"
        ),
        "unknown helper mode"
    );
    let quiet_stdout = mode == "--probe-ram" && ram_probe::wants_json_stdout();
    log_status(
        quiet_stdout,
        &format!("{version} · API {}", cef::api_version()),
    );
    let exe = env::current_exe()?;
    let dir = exe.parent().context("missing executable directory")?;
    check_files(dir, quiet_stdout)?;
    if mode == "--probe-ram" && ram_probe::is_pre_init_case() {
        return ram_probe::run_e5_coordinator();
    }
    let temp = tempfile::Builder::new().prefix("omasium-cef-").tempdir()?;
    let persistent_root = env::var_os("OMASIUM_CEF_ROOT_CACHE")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    let (root_cache_dir, main_cache_path, persist_session_cookies) =
        if let Some(ref persistent) = persistent_root {
            let main_dir = persistent.join("main");
            fs::create_dir_all(&main_dir).with_context(|| {
                format!(
                    "failed to create persistent CEF Main profile cache {}",
                    main_dir.display()
                )
            })?;
            (persistent.as_path(), Some(main_dir), 1)
        } else {
            (temp.path(), None, 0)
        };
    let settings = cef::Settings {
        browser_subprocess_path: exe.to_string_lossy().as_ref().into(),
        resources_dir_path: dir.to_string_lossy().as_ref().into(),
        locales_dir_path: dir.join("locales").to_string_lossy().as_ref().into(),
        root_cache_path: root_cache_dir.to_string_lossy().as_ref().into(),
        cache_path: main_cache_path
            .as_ref()
            .map(|p| p.to_string_lossy().as_ref().into())
            .unwrap_or_default(),
        persist_session_cookies,
        log_file: root_cache_dir
            .join("cef.log")
            .to_string_lossy()
            .as_ref()
            .into(),
        locale: "en-US".into(),
        windowless_rendering_enabled: 1,
        ..Default::default()
    };
    ensure!(
        cef::initialize(args, Some(&settings), Some(&mut app), ptr::null_mut()) == 1,
        "CEF initialization failed with code {}",
        cef::get_exit_code()
    );
    // Drop every CEF handle before shutdown, including on a failed check.
    let result = check_resources(quiet_stdout)
        .and_then(|_| check_zygote(&exe, dir, quiet_stdout))
        .and_then(|_| match mode.as_str() {
            "--fixture" => fixture::run(),
            "--frames" => frames::run(),
            "--live" => live::run(),
            #[cfg(target_os = "linux")]
            "--verify-gpu-ownership" => gpu_ownership::run(),
            "--probe-ram" => ram_probe::run(temp.path()),
            _ => Ok(()),
        });
    cef::shutdown();
    result?;
    temp.close()?;
    log_status(quiet_stdout, "CEF shut down cleanly");
    Ok(())
}
