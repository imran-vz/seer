#!/bin/sh
# Builds target/release/Seer.app from the release binary.
#
# The app links the FFmpeg libraries found by pkg-config at build time
# (Homebrew's, on a development Mac), so the bundle runs on this machine.
# A build for distribution must embed its own LGPL FFmpeg dylibs instead.
set -eu
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP=target/release/Seer.app
ICONSET=target/release/Seer.iconset

cargo build --release -p seer

rm -rf "$APP" "$ICONSET"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$ICONSET"
cp target/release/seer "$APP/Contents/MacOS/seer"

# Both drawings come from scripts/icon.py: the 9-row letter for 16 and 32pt,
# where the 12-row one blurs, and the 12-row letter from 128pt up.
for size in 16 32 128 256 512; do
    source=app-icon.png
    [ "$size" -le 32 ] && source=app-icon-small.png
    sips -z "$size" "$size" "$source" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) "$source" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Seer.icns"
rm -rf "$ICONSET"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Seer</string>
    <key>CFBundleDisplayName</key><string>Seer</string>
    <key>CFBundleIdentifier</key><string>codes.imran.seer</string>
    <key>CFBundleExecutable</key><string>seer</string>
    <key>CFBundleIconFile</key><string>Seer</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.video</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

# The re-encode worker as a launch agent, registered by the app the first
# time a re-encode starts: launchd starts it at login, as disks are
# mounted, and again if it crashed (any exit but 0), and it carries on with
# a run that was cut short. The app finds it by its name, <label>.plist.
mkdir -p "$APP/Contents/Library/LaunchAgents"
cat > "$APP/Contents/Library/LaunchAgents/codes.imran.seer.worker.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>codes.imran.seer.worker</string>
    <key>BundleProgram</key><string>Contents/MacOS/seer</string>
    <key>ProgramArguments</key>
    <array><string>seer</string><string>--reencode-worker</string></array>
    <key>AssociatedBundleIdentifiers</key>
    <array><string>codes.imran.seer</string></array>
    <key>KeepAlive</key>
    <dict><key>SuccessfulExit</key><false/></dict>
    <key>StartOnMount</key><true/>
</dict>
</plist>
PLIST

# Ad-hoc signature, enough to run locally. Distribution needs a Developer ID,
# and an ad-hoc build registers its launch agent again whenever it changes.
codesign --force --sign - "$APP" >/dev/null 2>&1
echo "Built $APP ($VERSION)"
