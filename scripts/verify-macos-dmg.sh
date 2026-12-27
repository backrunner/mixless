#!/bin/bash
# Mount a built DMG read-only and check the install layout, runtime and model path.
# Usage: scripts/verify-macos-dmg.sh <file.dmg> [standard|bundled]
# Optional env for `standard`:
#   MIXLESS_VERIFY_MODEL_DIR=<dir>          serve already-verified models over local loopback HTTP
#   MIXLESS_VERIFY_SKIP_MODEL_DOWNLOAD=1    skip the Apple Silicon standard download/inference smoke
set -euo pipefail

dmg="${1:?usage: verify-macos-dmg.sh <file.dmg>}"
variant="${2:-standard}"
mount="$(mktemp -d "${TMPDIR:-/tmp}/mixless-dmg-mount.XXXXXX")"
work=""
server_pid=""
cleanup() {
  if [[ -n "${server_pid}" ]]; then
    kill "${server_pid}" 2>/dev/null || true
    wait "${server_pid}" 2>/dev/null || true
  fi
  hdiutil detach "${mount}" -quiet 2>/dev/null || true
  rm -rf "${mount}"
  if [[ -n "${work}" ]]; then
    rm -rf "${work}"
  fi
}
trap cleanup EXIT

hdiutil attach "${dmg}" -readonly -nobrowse -noautoopen -mountpoint "${mount}" >/dev/null

fail() { echo "verify-macos-dmg: $*" >&2; exit 1; }
[ -x "${mount}/Mixless.app/Contents/MacOS/mixless" ] || fail "Mixless.app missing or not executable"
[ -f "${mount}/Mixless.app/Contents/Resources/Mixless.icns" ] || fail "app icon missing"
[ -L "${mount}/Applications" ] || fail "Applications symlink missing"
[ "$(readlink "${mount}/Applications")" = "/Applications" ] || fail "Applications symlink target wrong"
[ -f "${mount}/.DS_Store" ] || fail "Finder layout (.DS_Store) missing"
plutil -lint "${mount}/Mixless.app/Contents/Info.plist" >/dev/null || fail "Info.plist invalid"
# The updater runs this exact check before installing; keep the pipeline
# honest so a detritus xattr can never ship again.
codesign --verify --deep --strict "${mount}/Mixless.app" || fail "app fails strict codesign"
cargo run --locked -p mixless-tools -- verify-inference-runtime "${mount}/Mixless.app"
python3 - "${mount}/Mixless.app" <<'PY'
from pathlib import Path
import json
import os
import plistlib
import re
import subprocess
import sys
import tarfile

app = Path(sys.argv[1])
binary = app / "Contents/MacOS/mixless"
with (app / "Contents/Info.plist").open("rb") as source:
    info = plistlib.load(source)
assert info["LSMinimumSystemVersion"] == "12.0", info["LSMinimumSystemVersion"]
assert info["LSEnvironment"]["ORT_DISABLE_TELEMETRY"] == "1"
architectures = subprocess.check_output(["lipo", "-archs", str(binary)], text=True).split()
assert set(architectures) == {"arm64", "x86_64"}, architectures
for architecture in architectures:
    load_commands = subprocess.check_output(["otool", "-arch", architecture, "-l", str(binary)], text=True)
    minimum = re.search(r"cmd LC_BUILD_VERSION\s+cmdsize \d+\s+platform \S+\s+minos (\S+)", load_commands)
    assert minimum and minimum[1] == "12.0", f"Incorrect deployment target in {architecture}"
    links = subprocess.check_output(["otool", "-arch", architecture, "-L", str(binary)], text=True)
    for line in links.splitlines()[1:]:
        assert not any(part in line for part in (
            "/opt/homebrew/", "/usr/local/", "libavcodec", "libavformat",
            "libavutil", "libavfilter", "libswresample", "libx265",
        )), f"External audio dependency in {architecture}: {line}"
    # Exercise both slices without a developer shell masking missing libraries.
    environment = {key: value for key, value in os.environ.items() if not key.startswith("DYLD_")}
    build = json.loads(subprocess.check_output(
        ["arch", f"-{architecture}", str(binary), "--build-info"], text=True, env=environment,
    ))
    assert build["version"] == info["CFBundleShortVersionString"], build
resources = app / "Contents/Resources"
assert (resources / "THIRD_PARTY_NOTICES.md").stat().st_size > 0
for name in (
    "FFmpeg-COPYING.LGPLv2.1.txt",
    "FFmpeg-LICENSE.md.txt",
    "FFmpeg-BUILD.md",
    "BS-RoFormer-LICENSE.txt",
    "MSST-LICENSE.txt",
    "ONNX-Runtime-1.29-ThirdPartyNotices.txt",
):
    assert (resources / "Licenses" / name).stat().st_size > 0, name
with tarfile.open(resources / "Sources/ffmpeg-9.0.2-source.tar.gz") as archive:
    for name in ("COPYING.LGPLv2.1", "configure", "libavcodec/aacenc.c"):
        assert archive.getmember(f"ffmpeg-9.0.2/{name}").size > 0, name
print("verify-macos-dmg: both architectures start with the macOS 12 target; built-in audio, runtime and notices OK")
PY
models="${mount}/Mixless.app/Contents/Resources/models"
case "${variant}" in
  standard)
    [ ! -e "${models}" ] || fail "standard installer contains models"
    if MIXLESS_MODELS_OFFLINE=1 "${mount}/Mixless.app/Contents/MacOS/mixless" --check-bundled-models >/dev/null 2>&1; then
      fail "standard installer unexpectedly passed --check-bundled-models"
    fi
    if [[ "$(uname -m)" == "arm64" && "${MIXLESS_VERIFY_SKIP_MODEL_DOWNLOAD:-0}" != "1" ]]; then
      work="$(mktemp -d "${TMPDIR:-/tmp}/mixless-standard-models.XXXXXX")"
      if [[ -n "${MIXLESS_VERIFY_MODEL_DIR:-}" ]]; then
        cargo run --locked -p mixless-tools -- verify-models "${MIXLESS_VERIFY_MODEL_DIR}"
        port_file="${work}/server.port"
        python3 - "${MIXLESS_VERIFY_MODEL_DIR}" "${port_file}" <<'PY' &
import http.server
import socketserver
import sys

directory, port_file = sys.argv[1], sys.argv[2]
class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=directory, **kwargs)
    def log_message(self, format, *args):
        pass

with socketserver.TCPServer(("127.0.0.1", 0), QuietHandler) as httpd:
    with open(port_file, "w", encoding="utf-8") as f:
        f.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
        server_pid=$!
        for _ in $(seq 1 50); do
          [[ -s "${port_file}" ]] && break
          sleep 0.1
        done
        [[ -s "${port_file}" ]] || fail "local verification model server did not start"
        port="$(cat "${port_file}")"
        MIXLESS_DATA_DIR="${work}/data" \
          MIXLESS_MODEL_BASE_URL="http://127.0.0.1:${port}" \
          "${mount}/Mixless.app/Contents/MacOS/mixless" --check-model-download
      else
        MIXLESS_DATA_DIR="${work}/data" \
          "${mount}/Mixless.app/Contents/MacOS/mixless" --check-model-download
      fi
      cargo run --locked -p mixless-tools -- verify-models "${work}/data/models"
    fi
    ;;
  bundled)
    cargo run --locked -p mixless-tools -- verify-models "${models}"
    [ "$(uname -m)" = "arm64" ] || fail "bundled model inference check requires Apple Silicon"
    MIXLESS_MODELS_OFFLINE=1 "${mount}/Mixless.app/Contents/MacOS/mixless" --check-bundled-models
    ;;
  *) fail "unknown variant: ${variant}" ;;
esac
echo "verify-macos-dmg: OK"
