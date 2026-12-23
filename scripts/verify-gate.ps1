param(
    [switch]$Fast,
    [switch]$LintOnly,
    [switch]$SelfTest,
    [switch]$RequireLinux,
    [switch]$AllowSkipLinux,
    [string]$ZigWrapDir = ""
)

[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$ErrorActionPreference = "Stop"

$modeCount = @($Fast, $LintOnly, $SelfTest) | Where-Object { $_ } | Measure-Object | Select-Object -ExpandProperty Count
if ($modeCount -gt 1) {
    [Console]::Error.WriteLine("ERROR: Mode switches -Fast, -LintOnly, and -SelfTest are mutually exclusive.")
    exit 2
}
if ($RequireLinux -and ($Fast -or $LintOnly -or $SelfTest)) {
    [Console]::Error.WriteLine("ERROR: -RequireLinux cannot be combined with -Fast, -LintOnly, or -SelfTest.")
    exit 2
}
if ($RequireLinux -and $AllowSkipLinux) {
    [Console]::Error.WriteLine("ERROR: -RequireLinux cannot be combined with -AllowSkipLinux.")
    exit 2
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$pyScript = Join-Path $scriptDir "verify-gate.py"

$pyArgs = @("-B", $pyScript)
if ($SelfTest) {
    $pyArgs += "--self-test"
} elseif ($LintOnly) {
    $pyArgs += "--lint-only"
} elseif ($Fast) {
    $pyArgs += "--fast"
} else {
    $pyArgs += "--full"
}

if ($ZigWrapDir -ne "") {
    $pyArgs += @("--zig-wrap-dir", $ZigWrapDir)
}
if ($RequireLinux) {
    $pyArgs += "--require-linux"
}
if ($AllowSkipLinux) {
    $pyArgs += "--allow-skip-linux"
}

$pyExe = $null
$pyPrefix = @()
foreach ($cand in @(@("python", @()), @("python3", @()), @("py", @("-3")))) {
    $cmd = Get-Command $cand[0] -ErrorAction SilentlyContinue
    if ($cmd) {
        try {
            & $cmd.Source @($cand[1] + @("-B", "-c", "import sys; assert sys.version_info >= (3, 8)")) 2>$null
            if ($LASTEXITCODE -eq 0) {
                $pyExe = $cmd.Source
                $pyPrefix = $cand[1]
                break
            }
        } catch {
            # Skip broken WindowsApps alias stubs
        }
    }
}

if (-not $pyExe) {
    [Console]::Error.WriteLine("ERROR: No working Python >= 3.8 interpreter found in PATH.")
    exit 1
}

& $pyExe @($pyPrefix + $pyArgs)
exit $LASTEXITCODE
