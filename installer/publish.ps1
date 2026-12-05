# Publishes dist/RoomMic-setup.exe as the release v<version in Cargo.toml> on the commit being
# built, unless that release exists already. -DryRun prints what it would do and changes nothing.
param([switch]$DryRun)
$ErrorActionPreference = 'Stop'
$version = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).packages |
    Where-Object name -eq 'roommic' | Select-Object -ExpandProperty version
if (-not $version) { throw 'no roommic version in cargo metadata' }
$tag = "v$version"
$have = gh release list --limit 1000 --json tagName --jq '.[].tagName'
if ($LASTEXITCODE -ne 0) { throw 'could not list the releases' }
if ($have -contains $tag) { "Release $tag exists: nothing to publish."; exit 0 }
if ($DryRun) { "Would publish $tag on $env:GITHUB_SHA"; exit 0 }
gh release create $tag dist/RoomMic-setup.exe --target $env:GITHUB_SHA --title "RoomMic $tag" --generate-notes
