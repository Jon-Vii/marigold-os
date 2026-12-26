#!/usr/bin/env bash
# Assembles the new site (site/) as it would be published: the pages and only the
# files they use, both WebAssembly builds, and the firmware of a release.
#
#   tools/build_site.sh OUT_DIR [RELEASE_TAG]     default: the latest release
#
# OUT_DIR must be empty or not exist yet. SITE_WASM=prebuilt takes the
# WebAssembly already in site/shared instead of building it.
set -euo pipefail

out=${1:?usage: tools/build_site.sh OUT_DIR [RELEASE_TAG]}
tag=${2:-latest}
repo=${GITHUB_REPOSITORY:-Jon-Vii/marigold-os}
root=$(cd "$(dirname "$0")/.." && pwd)

mkdir -p "$out"
if [[ -n $(ls -A "$out") ]]; then
  echo "$out is not empty" >&2
  exit 1
fi
out=$(cd "$out" && pwd)

cd "$root/site"
cp --parents -RL index.html fonts.html share.png manifest-x4.json manifest-x3.json vendor \
  shared/{page,marigold,device}.css shared/{reader,solid,centre,tour}.js shared/marigold.svg \
  shared/art/{golden-touch,alice-illustrated,euclid}.epub shared/art/crane/midas{1,2,3}.jpg shared/art/{byrne.jpg,phone-shelf.png} \
  shared/art/paint/{gold-ember,ember-row,even}.png "$out"

if [[ ${SITE_WASM:-} == prebuilt ]]; then
  cp shared/x4_web_emulator.wasm shared/x3_web_emulator.wasm "$out/shared/"
else
  cd "$root/tools/web-emulator"
  built=target/wasm32-unknown-unknown/release/x4_web_emulator.wasm
  cargo build --target wasm32-unknown-unknown --release
  cp "$built" "$out/shared/x4_web_emulator.wasm"
  cargo build --target wasm32-unknown-unknown --release --features device-x3
  cp "$built" "$out/shared/x3_web_emulator.wasm"
fi

if [[ $tag == latest ]]; then
  tag=$(gh release view --repo "$repo" --json tagName --jq .tagName)
fi
gh release download "$tag" --repo "$repo" --dir "$out" \
  --pattern firmware-x4.bin --pattern firmware-x3.bin --pattern SHA256SUMS
(cd "$out" && sha256sum --check SHA256SUMS)

python3 - "$out" "$tag" <<'PY'
import html, json, pathlib, re, sys

site, version = pathlib.Path(sys.argv[1]), sys.argv[2]
index = site / "index.html"
page = index.read_text()
sizes = {d: f'{(site / f"firmware-{d}.bin").stat().st_size / 1e6:.1f} MB' for d in ("x4", "x3")}
for pattern, new in (
    (r'<b id="version">[^<]*</b>', f'<b id="version">{html.escape(version)}</b>'),
    (r'<b id="size"[^>]*>[^<]*</b>', f'<b id="size" data-x4="{sizes["x4"]}" data-x3="{sizes["x3"]}">{sizes["x4"]}</b>'),
):
    page, found = re.subn(pattern, lambda _: new, page)
    if found != 1:
        raise SystemExit(f"index.html: expected exactly one {pattern!r}, found {found}")
index.write_text(page)
for device in ("x4", "x3"):
    path = site / f"manifest-{device}.json"
    manifest = json.loads(path.read_text())
    manifest["version"] = version
    path.write_text(json.dumps(manifest, indent=2) + "\n")
PY

"$root/tools/verify_web_flasher.sh" "$out"
echo "site for $tag is in $out"
