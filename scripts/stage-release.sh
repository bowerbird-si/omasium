#!/usr/bin/env bash
set -euo pipefail

# Assemble self-contained, stripped Linux release archives (.tar.zst + .tar.gz)
# and BUILD_MANIFEST.json for Omasium (x86_64 and aarch64).

VERSION=""
ARCH="$(uname -m)"
TARGET_DIR="target/release"
OUTPUT_DIR="dist"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --target-dir) TARGET_DIR="$2"; shift 2 ;;
    --output-dir) OUTPUT_DIR="$2"; shift 2 ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z "$VERSION" ]]; then
  echo "Usage: $0 --version <semver> [--arch <x86_64|aarch64>] [--target-dir <dir>] [--output-dir <dir>]" >&2
  exit 2
fi

if [[ ! $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9][a-zA-Z0-9.-]*)?$ || $ARCH != "$(uname -m)" ]]; then
  echo "Expected a release version and a native target architecture" >&2
  exit 2
fi
WORKSPACE_VERSION="$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')"
if [[ $WORKSPACE_VERSION != "$VERSION" && ${OMASIUM_DRY_RUN:-0} != 1 ]]; then
  echo "Release $VERSION differs from workspace $WORKSPACE_VERSION" >&2
  exit 1
fi

BUNDLE_NAME="omasium-${VERSION}-linux-${ARCH}"
STAGE_ROOT="$(mktemp -d)"
trap 'rm -rf "$STAGE_ROOT"' EXIT

BUNDLE="${STAGE_ROOT}/${BUNDLE_NAME}"
mkdir -p \
  "${BUNDLE}/bin" \
  "${BUNDLE}/lib/omasium" \
  "${BUNDLE}/share/applications" \
  "${BUNDLE}/share/icons/hicolor/scalable/apps" \
  "${BUNDLE}/share/licenses/omasium" \
  "${OUTPUT_DIR}"

# Check the complete, unstripped engine before copying or running a candidate.
# Ordinary stock builds use the versioned CEF cache directly.
require_avc=${OMASIUM_REQUIRE_AVC:-0}
if [[ -f "$TARGET_DIR/engine.json" ]]; then
  engine_mode=$(scripts/cef-runtime verify --dist "$TARGET_DIR")
  if [[ $engine_mode == require-avc ]]; then require_avc=1; fi
fi

# 1. Core executables
for bin in omasium omasium-cef omasium-ctl omasium-mcp; do
  if [[ ! -x "${TARGET_DIR}/${bin}" ]]; then
    echo "Missing required release binary: ${TARGET_DIR}/${bin}" >&2
    exit 1
  fi
done

install -m755 "${TARGET_DIR}/omasium" "${BUNDLE}/lib/omasium/omasium"
install -m755 "${TARGET_DIR}/omasium-cef" "${BUNDLE}/lib/omasium/omasium-cef"
ln -s "../lib/omasium/omasium" "${BUNDLE}/bin/omasium"
install -m755 "${TARGET_DIR}/omasium-ctl" "${BUNDLE}/bin/omasium-ctl"
install -m755 "${TARGET_DIR}/omasium-mcp" "${BUNDLE}/bin/omasium-mcp"

# 2. CEF runtime libraries, resources, and locales staged by cef-dll-sys
CEF_REQUIRED_FILES=(
  libcef.so
  chrome-sandbox
  icudtl.dat
  v8_context_snapshot.bin
  chrome_100_percent.pak
  chrome_200_percent.pak
  resources.pak
)
CEF_OPTIONAL_FILES=(
  libEGL.so
  libGLESv2.so
  libvk_swiftshader.so
  libvulkan.so.1
  vk_swiftshader_icd.json
  snapshot_blob.bin
)

for f in "${CEF_REQUIRED_FILES[@]}"; do
  if [[ ! -f "${TARGET_DIR}/${f}" ]]; then
    echo "Missing required CEF runtime file: ${TARGET_DIR}/${f}" >&2
    exit 1
  fi
  cp -a "${TARGET_DIR}/${f}" "${BUNDLE}/lib/omasium/${f}"
done

for f in "${CEF_OPTIONAL_FILES[@]}"; do
  if [[ -f "${TARGET_DIR}/${f}" ]]; then
    cp -a "${TARGET_DIR}/${f}" "${BUNDLE}/lib/omasium/${f}"
  fi
done

if [[ ! -f "${TARGET_DIR}/locales/en-US.pak" ]]; then
  echo "Missing required CEF locale pack: ${TARGET_DIR}/locales/en-US.pak" >&2
  exit 1
fi
cp -a "${TARGET_DIR}/locales" "${BUNDLE}/lib/omasium/locales"

# Locate Chromium CREDITS.html from target dir or target/cef cache
CREDITS_SRC=""
if [[ -f "${TARGET_DIR}/CREDITS.html" ]]; then
  CREDITS_SRC="${TARGET_DIR}/CREDITS.html"
else
  CREDITS_SRC="$(find target/cef -maxdepth 4 -name CREDITS.html -print -quit 2>/dev/null || true)"
fi
if [[ -n "$CREDITS_SRC" && -f "$CREDITS_SRC" ]]; then
  install -m644 "$CREDITS_SRC" "${BUNDLE}/share/licenses/omasium/CHROMIUM_CREDITS.html"
fi

# Strip debug info from binaries and unstripped libcef.so (~2.5 GiB -> ~200 MiB)
if command -v strip >/dev/null 2>&1; then
  for elf in \
    "${BUNDLE}/lib/omasium/omasium" \
    "${BUNDLE}/lib/omasium/omasium-cef" \
    "${BUNDLE}/bin/omasium-ctl" \
    "${BUNDLE}/bin/omasium-mcp"; do
    strip --strip-unneeded "$elf" || true
  done
  for so in "${BUNDLE}/lib/omasium/"*.so "${BUNDLE}/lib/omasium/"*.so.*; do
    [[ -f "$so" ]] || continue
    strip --strip-unneeded "$so" || true
  done
fi

# 3. Desktop integration & docs
install -Dm644 packaging/org.omasium.Browser.metainfo.xml "${BUNDLE}/share/metainfo/org.omasium.Browser.metainfo.xml"
install -m644 packaging/omasium.desktop "${BUNDLE}/share/applications/omasium.desktop"
install -m644 packaging/omasium.svg "${BUNDLE}/share/icons/hicolor/scalable/apps/omasium.svg"
install -m644 README.md "${BUNDLE}/README.md"
install -Dm644 docs/implementation-status.md "${BUNDLE}/docs/implementation-status.md"
install -m644 docs/{implementation-roadmap,media-playback-plan,auth-extensions}.md "${BUNDLE}/docs/"
install -m644 SECURITY.md "${BUNDLE}/SECURITY.md"
# A local opt-in build verifies and tests the separately obtained engine.
install -Dm755 scripts/media-engine scripts/media-playback scripts/install-user -t "$BUNDLE/scripts"
install -Dm644 fixtures/compat-probe/{media-webgl-pdf.html,playback.js,compute.wasm,sample.pdf,tone.wav} -t "$BUNDLE/fixtures/compat-probe"
if [[ ! -f LICENSE ]]; then
  echo "Missing repository root LICENSE file" >&2
  exit 1
fi
install -m644 LICENSE "${BUNDLE}/share/licenses/omasium/LICENSE"
# The fonts Rune builds into the shell.
install -m644 packaging/licenses/{Inter,IBMPlexMono}-OFL.txt "${BUNDLE}/share/licenses/omasium/"

# Test exactly the stripped bytes that will be shipped. A stock build may
# advertise only its measured capabilities. A codec-enabled build must pass.
test_helper_profile() {
  if [[ ${OMASIUM_CI_PROFILE:-0} == 1 ]]; then
    scripts/ci-cef-profile "$1/lib/omasium/omasium-cef"
  fi
}
test_helper_profile "$BUNDLE"
media_flags=()
if [[ "$require_avc" == 1 ]]; then media_flags+=(--require-avc); fi
scripts/media-playback --helper "$BUNDLE/lib/omasium/omasium-cef" --out "$STAGE_ROOT/media.json" "${media_flags[@]}" >/dev/null
if [[ -f "$TARGET_DIR/engine.json" ]]; then
  cp "$TARGET_DIR/engine.json" "$BUNDLE/ENGINE_SOURCE.json"
fi

# 4. Reproducible BUILD_MANIFEST.json recording exact revisions & checksums
python3 - "$VERSION" "$ARCH" "${BUNDLE}/BUILD_MANIFEST.json" <<'PY'
import datetime, hashlib, json, pathlib, subprocess, sys, tomllib

version, arch, out_path = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
lock_bytes = pathlib.Path("Cargo.lock").read_bytes()
lock = tomllib.loads(lock_bytes.decode("utf-8"))
deps = {
    p["name"]: p["version"]
    for p in lock.get("package", [])
    if p.get("name") in ("rune", "cef", "cef-dll-sys", "adblock", "mlua", "ring")
}
git_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
rustc = subprocess.check_output(["rustc", "-V"], text=True).strip()

manifest = {
    "name": "omasium",
    "media": json.loads((out_path.parent.parent / "media.json").read_text()),
    "engine_source": (json.loads((out_path.parent / "ENGINE_SOURCE.json").read_text())
                      if (out_path.parent / "ENGINE_SOURCE.json").exists() else None),
    "version": version,
    "binary_version": tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"],
    "dirty_checkout": bool(subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=normal"])),
    "executables": {
        name: hashlib.sha256((out_path.parent / name).read_bytes()).hexdigest()
        for name in ("bin/omasium", "bin/omasium-ctl", "bin/omasium-mcp", "lib/omasium/omasium-cef")
    },
    "arch": arch,
    "git_sha": git_sha,
    "built_utc": datetime.datetime.now(datetime.UTC).isoformat(),
    "rustc": rustc,
    "cargo_lock_sha256": hashlib.sha256(lock_bytes).hexdigest(),
    "pinned_dependencies": deps,
}
out_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
PY

cp "${BUNDLE}/BUILD_MANIFEST.json" "${OUTPUT_DIR}/${BUNDLE_NAME}.manifest.json"

# 5. Compressed release archives (.tar.zst primary + .tar.gz fallback)
TAR_OPTS=(--sort=name --owner=0 --group=0 --numeric-owner "--mtime=@${SOURCE_DATE_EPOCH:-0}" -C "${STAGE_ROOT}" "${BUNDLE_NAME}")
tar -cf - "${TAR_OPTS[@]}" | zstd -T0 -19 -o "${OUTPUT_DIR}/${BUNDLE_NAME}.tar.zst"
tar -cf - "${TAR_OPTS[@]}" | gzip -9n > "${OUTPUT_DIR}/${BUNDLE_NAME}.tar.gz"

# 6. Verify both generated archives extract cleanly with all required files
VERIFY_ROOT="${STAGE_ROOT}/verify"
mkdir -p "${VERIFY_ROOT}/zst" "${VERIFY_ROOT}/gz"
zstd -dc "${OUTPUT_DIR}/${BUNDLE_NAME}.tar.zst" | tar -xf - -C "${VERIFY_ROOT}/zst"
tar -xzf "${OUTPUT_DIR}/${BUNDLE_NAME}.tar.gz" -C "${VERIFY_ROOT}/gz"
for flavor in zst gz; do
  for req in \
    "${BUNDLE_NAME}/bin/omasium" \
    "${BUNDLE_NAME}/bin/omasium-ctl" \
    "${BUNDLE_NAME}/bin/omasium-mcp" \
    "${BUNDLE_NAME}/lib/omasium/omasium" \
    "${BUNDLE_NAME}/lib/omasium/omasium-cef" \
    "${BUNDLE_NAME}/lib/omasium/libcef.so" \
    "${BUNDLE_NAME}/lib/omasium/locales/en-US.pak" \
    "${BUNDLE_NAME}/share/metainfo/org.omasium.Browser.metainfo.xml" \
    "${BUNDLE_NAME}/share/licenses/omasium/LICENSE" \
    "${BUNDLE_NAME}/share/licenses/omasium/Inter-OFL.txt" \
    "${BUNDLE_NAME}/share/licenses/omasium/IBMPlexMono-OFL.txt" \
    "${BUNDLE_NAME}/BUILD_MANIFEST.json"; do
    if [[ ! -e "${VERIFY_ROOT}/${flavor}/${req}" ]]; then
      echo "Archive verification (${flavor}) missing expected entry: ${req}" >&2
      exit 1
    fi
  done
  extracted="$VERIFY_ROOT/$flavor/$BUNDLE_NAME"
  cmp "$BUNDLE/BUILD_MANIFEST.json" "$extracted/BUILD_MANIFEST.json"
  for bin in omasium omasium-ctl omasium-mcp; do
    cmp "$BUNDLE/bin/$bin" "$extracted/bin/$bin"
    if [[ "$("$extracted/bin/$bin" --version)" != "$bin $WORKSPACE_VERSION" ]]; then
      echo "Unexpected $bin version in $flavor archive" >&2
      exit 1
    fi
  done
  cmp "$BUNDLE/lib/omasium/omasium-cef" "$extracted/lib/omasium/omasium-cef"
  cmp "$BUNDLE/lib/omasium/libcef.so" "$extracted/lib/omasium/libcef.so"
  if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$extracted/share/applications/omasium.desktop"
  fi
  if [[ ${OMASIUM_TEST_ARCHIVES:-0} == 1 ]]; then
    case "$flavor" in
      zst) scenario=--recovery ;;
      gz) scenario=--passkey ;;
    esac
    test_helper_profile "$extracted"
    OMASIUM_TEST_BIN_DIR="$extracted/bin" scripts/live-smoke "$scenario"
    if [[ "$flavor" == zst ]]; then
      OMASIUM_TEST_BIN_DIR="$extracted/bin" scripts/live-smoke --approval
      OMASIUM_TEST_BIN_DIR="$extracted/bin" scripts/live-smoke --automation
      OMASIUM_TEST_BIN_DIR="$extracted/bin" scripts/live-smoke --moves
      if [[ -n ${OMASIUM_UPGRADE_FROM:-} ]]; then
        scripts/upgrade-smoke --old "$OMASIUM_UPGRADE_FROM" --new "$extracted/bin/omasium"
      fi
    fi
  fi
done

echo "Staged and verified release bundles:"
ls -lh "${OUTPUT_DIR}/${BUNDLE_NAME}".*
