#!/bin/sh
# Builds target/bundle/OpenLaTeX.app with an ad-hoc signature.
set -eu
cd "$(dirname "$0")/.."

version="0.1.0-alpha.1"
app="target/bundle/OpenLaTeX.app"

cargo build --release --locked -p openlatex-desktop
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/openlatex "$app/Contents/MacOS/openlatex"

icons="target/bundle/OpenLaTeX.iconset"
rm -rf "$icons"
mkdir -p "$icons"
for size in 16 32 128; do
  for scale in 1 2; do
    pixels=$((size * scale))
    suffix=""
    [ "$scale" = 1 ] || suffix="@2x"
    sips -z "$pixels" "$pixels" apps/desktop/icons/icon.png \
      --out "$icons/icon_${size}x${size}${suffix}.png" >/dev/null
  done
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/OpenLaTeX.icns"
rm -rf "$icons"

cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>OpenLaTeX</string>
  <key>CFBundleDisplayName</key><string>OpenLaTeX</string>
  <key>CFBundleIdentifier</key><string>in.openlatex.desktop</string>
  <key>CFBundleExecutable</key><string>openlatex</string>
  <key>CFBundleIconFile</key><string>OpenLaTeX</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSHumanReadableCopyright</key><string>Copyright (c) 2026 Anshuman Tripathy, MIT License</string>
</dict>
</plist>
PLIST

codesign --force --sign - "$app"
codesign --verify --strict "$app"
echo "$app"
