# Puts the files the self-installing roommic.exe carries (feature "bundle") into
# resources/bundle on a CI runner: the pinned copy made by gather.ps1 and published
# as release bundle-usbip-0.9.8.1, each file checked against bundle.sha256.
# Running usbip-win2's own installer on the runner crashed once (0xC0000374, v0.4.4).
$ErrorActionPreference = 'Stop'
$out = Join-Path $PSScriptRoot '..\resources\bundle'
$zip = Join-Path $env:TEMP 'RoomMic-bundle.zip'
Invoke-WebRequest 'https://github.com/Gruffuss/RoomMic/releases/download/bundle-usbip-0.9.8.1/RoomMic-bundle.zip' -OutFile $zip
Expand-Archive $zip $out -Force
foreach ($line in Get-Content (Join-Path $PSScriptRoot 'bundle.sha256')) {
    $hash, $name = $line -split '\s+', 2
    $actual = (Get-FileHash (Join-Path $out $name)).Hash
    if ($actual -ne $hash) { throw "$name has hash $actual, expected $hash" }
    "{0,-20} ok" -f $name
}
