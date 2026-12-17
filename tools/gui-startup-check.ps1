<#
.SYNOPSIS
Start the release desktop window on Windows and require that it stays up.

.DESCRIPTION
What: runs a built pickaxe_gui.exe with no arguments (as a double-click opens
it) and passes when, after -Seconds, the program is still running, its main
window has the window's title, and nothing it printed contains "panicked at".
Why: a release build that cannot open its window (no wgpu backend compiled
in, no adapter, a surface or presenter that fails) still answers --version
and --help; issue #186. Linux and macOS run tools/gui_startup_check.py.
Look here if: the release workflow fails at "Start the desktop GUI" on
Windows.

The run gets its own settings folder through PICKAXE_CONFIG with update
checks off, so it never asks GitHub for releases or installs one.
#>
param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [double]$Seconds = 15,
    [string]$Title = 'Pickaxe'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$binaryPath = (Resolve-Path -LiteralPath $Binary).Path
$name = Split-Path -Leaf $binaryPath
$root = Join-Path ([IO.Path]::GetTempPath()) ('pickaxe-gui-check-' + [guid]::NewGuid().ToString('N'))
$updates = Join-Path $root 'pickaxe\updates'
New-Item -ItemType Directory -Force -Path $updates | Out-Null
Set-Content -LiteralPath (Join-Path $updates 'settings.json') -Value '{"check":false}' -Encoding ascii
$stdout = Join-Path $root 'stdout.log'
$stderr = Join-Path $root 'stderr.log'

$env:PICKAXE_CONFIG = Join-Path $root 'pickaxe\config.json'
$process = Start-Process -FilePath $binaryPath -PassThru -NoNewWindow `
    -RedirectStandardOutput $stdout -RedirectStandardError $stderr
# Holding the handle keeps ExitCode readable after the program exits.
$null = $process.Handle

$deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
$windowSeen = $false
while ([DateTime]::UtcNow -lt $deadline -and -not $process.HasExited) {
    $process.Refresh()
    if ($process.MainWindowTitle -ceq $Title) { $windowSeen = $true }
    Start-Sleep -Milliseconds 250
}

$problems = @()
if ($process.HasExited) {
    $problems += "it exited with status $($process.ExitCode) before $Seconds s"
} else {
    $process.Refresh()
    if ($process.MainWindowTitle -ceq $Title) { $windowSeen = $true }
    if (-not $windowSeen) {
        $problems += "no window titled '$Title' was open (main window: '$($process.MainWindowTitle)')"
    }
    # The program and anything it started.
    & taskkill.exe /PID $process.Id /T /F | Out-Null
    if (-not $process.WaitForExit(10000)) {
        $problems += 'it was still running 10 s after taskkill'
    }
}

$output = @($stdout, $stderr) | ForEach-Object {
    if (Test-Path -LiteralPath $_) { Get-Content -LiteralPath $_ -Raw }
} | Where-Object { $_ }
$output = ($output -join "`n").TrimEnd()
if ($output.Contains('panicked at')) {
    $problems += 'its output has "panicked at"'
}

Write-Output "--- $name output ---"
if ($output) { Write-Output $output } else { Write-Output '(nothing)' }
Write-Output '---'
Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
if ($problems.Count -gt 0) {
    foreach ($problem in $problems) { [Console]::Error.WriteLine("${name}: $problem") }
    exit 1
}
Write-Output "${name}: its window open after $Seconds s, no panic"
exit 0
