# Collects the files the self-installing roommic.exe carries (feature "bundle")
# into resources/bundle from an installed usbip-win2 0.9.8.1: its Microsoft-signed
# driver packages are copied unchanged from the driver store.
$ErrorActionPreference = 'Stop'
# Where usbip-win2 is missing (a CI runner), install the pinned release from its GitHub first.
if (-not (Test-Path 'C:\Program Files\USBip\usbip.exe')) {
    $setup = Join-Path $env:TEMP 'USBip-0.9.8.1-x64.exe'
    Invoke-WebRequest 'https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-x64.exe' -OutFile $setup
    $p = Start-Process $setup '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "usbip-win2 setup exited with $($p.ExitCode)" }
}
$out = Join-Path $PSScriptRoot '..\resources\bundle'
New-Item -ItemType Directory -Force $out | Out-Null
$store = 'C:\Windows\System32\DriverStore\FileRepository'
foreach ($drv in 'usbip2_filter', 'usbip2_ude') {
    $dir = Get-ChildItem $store -Directory -Filter "$drv.inf_amd64_*" | Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $dir) { throw "$drv driver package not found in the driver store" }
    foreach ($ext in 'inf', 'sys', 'cat') { Copy-Item (Join-Path $dir.FullName "$drv.$ext") $out }
}
# resources.dll holds usbip.exe's messages, loaded at run time.
foreach ($f in 'usbip.exe', 'devnode.exe', 'libusbip.dll', 'resources.dll') { Copy-Item "C:\Program Files\USBip\$f" $out }
$vc = Join-Path $out 'vc_redist.x64.exe'
if (-not (Test-Path $vc)) { Invoke-WebRequest 'https://aka.ms/vs/17/release/vc_redist.x64.exe' -OutFile $vc }
foreach ($f in Get-ChildItem $out -Include *.sys, *.cat, *.exe, *.dll -Recurse) {
    $s = Get-AuthenticodeSignature $f.FullName
    "{0,-20} {1,9} {2} {3}" -f $f.Name, $f.Length, $s.Status, $(if ($s.SignerCertificate) { $s.SignerCertificate.Subject.Split(',')[0] } else { 'unsigned' })
}
