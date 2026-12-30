# Builds the Windows installer.
#
# Three things have to happen in order, and the order is the reason this is a
# script rather than a line in the README. `cargo tauri build` bundles
# whatever is sitting in target/release at the moment it runs: it builds the
# app binary itself, but the CLI, the native messaging host and the built
# extension are resources it only copies. A stale native messaging host is
# the kind of bug that surfaces as "downloads sometimes go to the browser
# instead", weeks later, on someone else's PC.
#
# It happened anyway. 0.4.0 was bundled without this script and shipped
# idm.exe from 0.2.2, so tauri.conf.json now builds those two itself however
# the bundler is started. The extension is still only built here.

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "==> Building the extension" -ForegroundColor Cyan
node extension/build.mjs
if ($LASTEXITCODE -ne 0) { throw "extension build failed" }

# The installer registers one specific extension id with every browser. If
# the keypair were regenerated without this file being updated, the
# registration would name an id no browser will ever present, the extension
# would be refused at launch, and nothing would say why. Cheaper to fail here.
Write-Host "==> Checking the pinned extension id" -ForegroundColor Cyan
$pinned = (Get-Content extension/keys/chromium.pub.txt -TotalCount 1).Trim()
$hook = Get-Content app/src-tauri/installer-hooks.nsh -Raw
if ($hook -notmatch '!define\s+IDM_EXTENSION_ID\s+"([a-p]{32})"') {
    throw "could not find IDM_EXTENSION_ID in app/src-tauri/installer-hooks.nsh"
}
$declared = $Matches[1]
if ($declared -ne $pinned) {
    throw @"
the installer would register the wrong extension id.

  installer-hooks.nsh : $declared
  extension/keys      : $pinned

The keypair was regenerated. Update IDM_EXTENSION_ID in
app/src-tauri/installer-hooks.nsh to $pinned and rebuild.
"@
}
Write-Host "    $declared" -ForegroundColor DarkGray

# Rust writes the full path of every source file into a program, for its panic
# messages, and dependencies live under the user's profile -- so without this
# the published installer carries the name of whoever built it, thousands of
# times over. The encoded form because the path may contain a space, which is
# what the ordinary RUSTFLAGS splits on. It replaces .cargo/config.toml's
# flags rather than adding to them, so the cfg from there is repeated.
#
# crt-static puts Microsoft's C runtime inside the programs. Otherwise they need
# VCRUNTIME140.dll, which most PCs have because something else brought it, and
# on one that does not have it none of the three will start.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--cfg", "reqwest_unstable",
    "-C", "target-feature=+crt-static",
    "--remap-path-prefix", "$cargoHome=cargo",
    "--remap-path-prefix", "$PSScriptRoot=divinepulse"
) -join [char]0x1f

# The same for C. aws-lc puts `__FILE__` in its error reporting, and rustc's
# remapping does not reach a different compiler. `CL` is read by cl.exe itself
# and understands quotes, where CFLAGS would be split at the space. Both
# spellings of the folder, because aws-lc's build switches to the short one
# (PROGRA~1 and the like) as soon as the long one has a space in it.
$folders = New-Object -ComObject Scripting.FileSystemObject
$env:CL = "/d1trimfile:`"$cargoHome`" /d1trimfile:`"$($folders.GetFolder($cargoHome).ShortPath)`""

# Before the bundler, because it copies these rather than building them.
Write-Host "==> Building the CLI and the native messaging host" -ForegroundColor Cyan
cargo build --release -p idm-cli -p idm-host
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

Write-Host "==> Bundling" -ForegroundColor Cyan
cargo tauri build --config app/src-tauri/tauri.conf.json
if ($LASTEXITCODE -ne 0) { throw "cargo tauri build failed" }

# Checked rather than trusted: a dependency's C code has its own ways of
# recording where it was compiled.
Write-Host "==> Checking the programs for personal paths and missing pieces" -ForegroundColor Cyan
$latin1 = [Text.Encoding]::GetEncoding(28591)
$profiles = $env:USERPROFILE, $folders.GetFolder($env:USERPROFILE).ShortPath
$profiles += $profiles | ForEach-Object { $_.Replace('\', '/') }
foreach ($name in "divinepulse.exe", "idm.exe", "idm-host.exe") {
    $text = $latin1.GetString([IO.File]::ReadAllBytes((Resolve-Path "target/release/$name")))
    if ($text -match "(?i)\b(VCRUNTIME|MSVCP)\d+(_\d+)?\.dll\0") {
        throw "$name needs $($Matches[0].TrimEnd([char]0)), which not every PC has."
    }
    # Without its zero bytes as well, which is how wide text reads as plain.
    $narrowed = $text.Replace("`0", "")
    foreach ($path in $profiles) {
        if ($text.IndexOf($path, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
            $narrowed.IndexOf($path, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw @"
$name contains the path of the user profile it was built under.

If its C dependencies were compiled before without this script, cargo reuses
them as they are. Clear them and run this again:
  cargo clean --release -p aws-lc-sys
"@
        }
    }
}

$installer = Get-ChildItem target/release/bundle/nsis/*.exe -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $installer) { throw "the bundler reported success but produced no installer" }

$mb = [math]::Round($installer.Length / 1MB, 1)
Write-Host ""
Write-Host "Installer: $($installer.FullName)  ($mb MB)" -ForegroundColor Green
Write-Host ""
Write-Host "It is not code-signed, so SmartScreen will warn on first run:" -ForegroundColor Yellow
Write-Host "  More info -> Run anyway." -ForegroundColor Yellow
