# Runs cargo-mutants on the whole workspace. Arguments are passed on to it:
#
#   powershell -ExecutionPolicy Bypass -File scripts/mutants.ps1 -j 4
#
# The tests run code that is wrong on purpose, so they get a home folder and a
# temporary folder of their own, out of reach of your queue and settings.

$ErrorActionPreference = 'Stop'

$box = Join-Path ([IO.Path]::GetTempPath()) "rtq-mutants-$PID"
$box = (New-Item -ItemType Directory -Force $box).FullName
New-Item -ItemType Directory -Force "$box\home", "$box\tmp" | Out-Null

# Cargo and rustup would otherwise be looked for in the new home folder.
if (-not $env:CARGO_HOME) { $env:CARGO_HOME = "$env:USERPROFILE\.cargo" }
if (-not $env:RUSTUP_HOME) { $env:RUSTUP_HOME = "$env:USERPROFILE\.rustup" }
$env:USERPROFILE = "$box\home"
$env:HOME = "$box\home"
$env:RTQ_HOME = "$box\home\.rtq"
$env:TEMP = "$box\tmp"
$env:TMP = "$box\tmp"
$env:RTQ_NO_TRAY = '1'

$status = 1
try {
    Push-Location (Split-Path $PSScriptRoot)
    # Code for other systems is not compiled here, so no test could catch a
    # change to it.
    cargo mutants --workspace --exclude '**/unix.rs' --exclude '**/unix/**' @args
    $status = $LASTEXITCODE
}
finally {
    Pop-Location
    # A mutant can break `rtq stop` and leave a background process behind. Only
    # programs built inside this run's folder are ended.
    Get-CimInstance Win32_Process |
        Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith("$box\") } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Seconds 1
    Remove-Item -Recurse -Force $box -ErrorAction SilentlyContinue
}
exit $status
