#!/usr/bin/env bash
# Generate Windows Package Manager (winget) manifests for a published GitHub Release.
#
# Usage: scripts/generate-winget.sh [tag] [out_dir]
# Example: scripts/generate-winget.sh v0.6.0 ./dist-winget
#
# Submit the generated manifests/z/zhitongblog/Ziplark/<version>/ folder as a PR
# to https://github.com/microsoft/winget-pkgs (or run `wingetcreate submit`).
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="$(grep -m1 '"version"' src-tauri/tauri.conf.json | sed -E 's/.*"version": *"([^"]+)".*/\1/')"
TAG="${1:-v$VERSION}"
VER="${TAG#v}"
REPO="${GITHUB_REPOSITORY:-zhitongblog/ziplark}"
OUT_BASE="${2:-./dist-winget}"
PKG_ID="zhitongblog.Ziplark"
OUT_DIR="${OUT_BASE}/manifests/z/zhitongblog/Ziplark/${VER}"

EXE_NAME="Ziplark_${VER}_x64-setup.exe"
EXE_URL="https://github.com/${REPO}/releases/download/${TAG}/${EXE_NAME}"

echo "▶ Generating winget manifests for ${PKG_ID} @ ${TAG} (version ${VER})…"

WORK="$(mktemp -d /tmp/ziplark-winget.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

gh release download "$TAG" --repo "$REPO" --dir "$WORK" --pattern "$EXE_NAME"
SHA_EXE="$(shasum -a 256 "$WORK/$EXE_NAME" | awk '{print toupper($1)}')"
echo "  ${EXE_NAME} SHA256: ${SHA_EXE}"

mkdir -p "$OUT_DIR"

cat > "${OUT_DIR}/${PKG_ID}.yaml" <<EOF
# Created with scripts/generate-winget.sh
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.version.1.6.0.schema.json

PackageIdentifier: ${PKG_ID}
PackageVersion: ${VER}
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.6.0
EOF

cat > "${OUT_DIR}/${PKG_ID}.installer.yaml" <<EOF
# Created with scripts/generate-winget.sh
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.installer.1.6.0.schema.json

PackageIdentifier: ${PKG_ID}
PackageVersion: ${VER}
InstallerLocale: en-US
InstallerType: nullsoft
Scope: user
UpgradeBehavior: install
FileExtensions:
  - zip
  - rar
  - 7z
  - tar
  - gz
  - tgz
  - bz2
  - xz
  - zst
  - lz4
  - iso
  - cab
  - deb
  - rpm
  - pkg
Installers:
  - Architecture: x64
    InstallerUrl: ${EXE_URL}
    InstallerSha256: ${SHA_EXE}
ManifestType: installer
ManifestVersion: 1.6.0
EOF

cat > "${OUT_DIR}/${PKG_ID}.locale.en-US.yaml" <<EOF
# Created with scripts/generate-winget.sh
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json

PackageIdentifier: ${PKG_ID}
PackageVersion: ${VER}
PackageLocale: en-US
Publisher: doaipm
PublisherUrl: https://ziplark.com
PublisherSupportUrl: https://github.com/${REPO}/issues
PrivacyUrl: https://ziplark.com/privacy/
Author: doaipm
PackageName: Ziplark
PackageUrl: https://ziplark.com
License: MIT
LicenseUrl: https://github.com/${REPO}/blob/main/LICENSE
Copyright: Copyright (c) 2026 doaipm
ShortDescription: Free, fast, cross-platform archiver for ZIP, RAR, 7z, tar, ISO, and more.
Description: >-
  Ziplark is a free, open-source, cross-platform archiver built in Rust.
  Extract ZIP, RAR (incl. RAR5 & multi-volume), 7z, tar, ISO, DEB, RPM, PKG,
  and CAB; create AES-256 encrypted ZIP, 7z, and tar archives; preview, grep,
  diff, and hash files inside archives without extracting.
Moniker: ziplark
Tags:
  - archive
  - archiver
  - compression
  - extract
  - rar
  - unrar
  - unzip
  - zip
  - 7z
  - tar
ReleaseNotesUrl: https://github.com/${REPO}/releases/tag/${TAG}
ManifestType: defaultLocale
ManifestVersion: 1.6.0
EOF

echo "✓ Manifests written to ${OUT_DIR}"
echo "  Next: validate with 'winget validate ${OUT_DIR}' on Windows and submit a PR to microsoft/winget-pkgs."
