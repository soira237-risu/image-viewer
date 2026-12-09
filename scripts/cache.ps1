<#
.SYNOPSIS
Keeps the build cache (target/) from growing: deletes exactly the build output the current
workspace no longer uses, and reports size and free space.

.DESCRIPTION
Cargo never deletes old build output (rust-lang/cargo#13136). Each change of dependency
versions, features, profiles or the compiler adds a new unit folder
(target/<profile>/build/<package>/<hash>/) beside the old ones, so target/ only grows.

The sweep asks Cargo which units the standard commands use — `build`, `clippy` and `check`,
all with `--workspace --all-targets` (`cargo test` uses the units of `build --all-targets`) —
from their JSON messages, and deletes every other unit folder. Executables and libraries that
Cargo copies to target/<profile>/ are hard links into their unit folders; those folders are
found through the links. An incremental cache is kept when it was written together with a live
unit (within minutes before the unit's fingerprint) and deleted otherwise. A release build
untouched for -StaleDays is deleted (release builds are only for measuring; use -IncludeRelease
to sweep it like debug instead).

scripts/package.ps1 deletes its build tree (target/package-build) whenever its run ends. A tree
whose run was killed (no live owner in .package-run, no .package-kept mark) is deleted here, one
kept with -KeepBuild once unused for -StaleDays. In target/dist only the packages of the most
recently packaged version are kept; staging folders of interrupted runs are deleted. These need
no cargo commands, so -Auto removes them even below its limit.

Nothing is deleted when another Cargo or rustc is running, or when any of the commands fails
(the set of live units would be incomplete).

Exit codes: 0 = done and within limits, 1 = over a limit afterwards, 2 = skipped (busy or a
command failed).

.EXAMPLE
pwsh -File scripts/cache.ps1               # sweep stale output, report
pwsh -File scripts/cache.ps1 -DryRun       # show what would be deleted
pwsh -File scripts/cache.ps1 -Report       # sizes only, no cargo commands
pwsh -File scripts/cache.ps1 -Clean        # delete target/ entirely (also works when the disk is full)
pwsh -File scripts/cache.ps1 -Auto         # sweep only when target/ is over 15 GB or the drive is low
                                           # (run in the background at every Claude Code session start)
#>
param(
    [switch]$Report,
    [switch]$DryRun,
    [switch]$Clean,
    [switch]$IncludeRelease,
    # for the session-start hook: sweep only when target/ is over -AutoGB or the drive is low
    [switch]$Auto,
    [double]$AutoGB = 15,
    [int]$StaleDays = 7,
    [double]$MaxTargetGB = 20,
    [double]$MinFreeGB = 30
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$target = Join-Path $root 'target'
$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$nasm = Join-Path $env:LOCALAPPDATA 'bin\NASM'
if ((Test-Path $nasm) -and -not ($env:PATH -split ';' -contains $nasm)) { $env:PATH = "$nasm;$env:PATH" }

function Get-SizeGB([string]$Path) {
    if (-not (Test-Path $Path)) { return 0.0 }
    return [double](Get-ChildItem $Path -Recurse -File -Force -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum / 1GB
}

function Show-Status([string]$Label) {
    $drive = (Get-Item $root).PSDrive
    $free = [double](Get-PSDrive $drive.Name).Free / 1GB
    $total = Get-SizeGB $target
    "{0}target {1:N1} GB (debug {2:N1}, release {3:N1}, package-build {4:N1}) | {5}: {6:N1} GB free" -f $Label, $total,
        (Get-SizeGB (Join-Path $target 'debug')), (Get-SizeGB (Join-Path $target 'release')),
        (Get-SizeGB (Join-Path $target 'package-build')), $drive.Name, $free
    return @{ Total = $total; Free = $free }
}

function Test-Limits($s) {
    $over = @()
    if ($s.Total -gt $MaxTargetGB) { $over += "target over $MaxTargetGB GB" }
    if ($s.Free -lt $MinFreeGB) { $over += "less than $MinFreeGB GB free" }
    if ($over) { Write-Host "over the limit: $($over -join ', ') — run with -Clean to delete target/ entirely"; return 1 }
    return 0
}

# True while the package run that wrote $LockFile (its process id and start time) is running.
# The same check is in scripts/package.ps1, which writes the file.
function Test-PackageRunLive([string]$LockFile) {
    if (-not (Test-Path -LiteralPath $LockFile)) { return $false }
    try {
        $id, $ticks = (Get-Content -LiteralPath $LockFile -Raw).Trim() -split '\s+'
        $proc = Get-Process -Id ([int]$id) -ErrorAction Stop
    } catch { return $false }
    try { return $proc.StartTime.ToUniversalTime().Ticks -eq [long]$ticks } catch { return $proc.ProcessName -in 'pwsh', 'powershell' }
}

function Remove-Item-Safe([string]$Path) {
    if ($DryRun) { Write-Host "  would delete $($Path.Substring($target.Length + 1))"; return }
    Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction SilentlyContinue
}

if ($Clean) {
    Show-Status 'before: ' | Select-Object -First 1
    Push-Location $root
    try { & $cargo clean } finally { Pop-Location }
    $s = Show-Status 'after:  '; $s[0]; exit 0
}

# scripts/package.ps1 builds in target/package-build and deletes it when the run ends, even on
# failure. A tree is left only by a killed run (owner gone, no mark) or kept on purpose with
# -KeepBuild (marked .package-kept): the first is deleted, the second once unused for -StaleDays.
function Invoke-PackageSweep {
    $packageBuild = Join-Path $target 'package-build'
    $packageLive = Test-PackageRunLive (Join-Path $packageBuild '.package-run')
    if (Test-Path -LiteralPath $packageBuild) {
        $kept = Get-Item -LiteralPath (Join-Path $packageBuild '.package-kept') -Force -ErrorAction SilentlyContinue
        if ($packageLive) {
            'package-build: kept (a package run is using it)'
        } elseif ($kept -and $kept.LastWriteTime -ge (Get-Date).AddDays(-$StaleDays)) {
            "package-build: kept (-KeepBuild, used within $StaleDays days)"
        } else {
            Remove-Item-Safe $packageBuild
            "package-build: $(if ($kept) { "kept with -KeepBuild but unused for $StaleDays days" } else { 'left by an interrupted package run' }), $(if ($DryRun) { 'would be deleted' } else { 'deleted' })"
        }
    }
    # target/dist keeps the packages of the most recently packaged version; staging folders exist
    # only while a run is writing the zips
    $dist = Join-Path $target 'dist'
    if ((Test-Path -LiteralPath $dist) -and -not $packageLive) {
        $pattern = '^image-viewer-(?<v>.+?)-x86_64-windows(-symbols)?(\.zip(\.sha256)?)?$'
        $newest = Get-ChildItem -LiteralPath $dist -File -Force | Where-Object { $_.Name -match $pattern -and $_.Extension -eq '.zip' } |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        $keep = if ($newest -and $newest.Name -match $pattern) { $Matches.v }
        $n = 0
        foreach ($item in Get-ChildItem -LiteralPath $dist -Force) {
            if ($item.Name -notmatch $pattern) { continue }
            if (-not $item.PSIsContainer -and $Matches.v -eq $keep) { continue }
            Remove-Item-Safe $item.FullName
            $n++
        }
        if ($n) { "dist: $n items of older versions or interrupted runs $(if ($DryRun) { 'found' } else { 'deleted' }), kept $(if ($keep) { $keep } else { 'nothing' })" }
    }
}

$before = Show-Status 'before: '
$before[0]
$busy = Get-Process cargo, rustc, clippy-driver, rustdoc -ErrorAction SilentlyContinue
if ($Auto -and $before[1].Total -le $AutoGB -and $before[1].Free -ge $MinFreeGB) {
    # leftovers of package runs need no cargo commands, so they go even below the limit
    if (-not $busy -and (Test-Path $target)) { Invoke-PackageSweep }
    "auto: below $AutoGB GB, nothing else to do"; exit 0
}
if ($Report -or -not (Test-Path $target)) { exit (Test-Limits $before[1]) }

if ($busy) { "skipped: another build is running ($(($busy | ForEach-Object Name | Sort-Object -Unique) -join ', '))"; exit 2 }
Invoke-PackageSweep

# Unit folders and copied outputs that the given cargo commands use.
function Get-LiveSet([string]$Profile, $Commands) {
    $units = @{}; $files = @{}
    $profileDir = Join-Path $target $Profile
    foreach ($cmd in $Commands) {
        Push-Location $root
        try { $lines = & $cargo @cmd --locked --message-format=json --quiet 2>$null; $code = $LASTEXITCODE } finally { Pop-Location }
        if ($code -ne 0) { throw "cargo $($cmd -join ' ') failed (exit $code)" }
        foreach ($line in $lines) {
            if (-not $line.StartsWith('{"reason":"compiler-artifact"') -and -not $line.StartsWith('{"reason":"build-script-executed"')) { continue }
            $m = $line | ConvertFrom-Json
            $paths = @($m.filenames) + @($m.executable) + @($m.out_dir)
            foreach ($p in $paths) {
                if (-not $p -or -not $p.StartsWith($profileDir, [StringComparison]::OrdinalIgnoreCase)) { continue }
                $rel = $p.Substring($profileDir.Length + 1) -split '[\\/]'
                if ($rel.Length -ge 3 -and $rel[0] -eq 'build') { $units["$($rel[1])\$($rel[2])"] = $true }
                else { $files[(Resolve-Path -LiteralPath $p -ErrorAction SilentlyContinue).Path] = $true }
            }
        }
    }
    # copies in target/<profile>/ are hard links into their unit folders
    foreach ($f in @($files.Keys)) {
        if (-not $f) { continue }
        foreach ($link in (fsutil hardlink list $f 2>$null)) {
            $full = (Split-Path $root -Qualifier) + $link
            if ($full.StartsWith($profileDir, [StringComparison]::OrdinalIgnoreCase)) {
                $rel = $full.Substring($profileDir.Length + 1) -split '[\\/]'
                if ($rel.Length -ge 3 -and $rel[0] -eq 'build') { $units["$($rel[1])\$($rel[2])"] = $true }
            }
        }
    }
    # the workspace's own packages: the only ones Cargo compiles incrementally
    Push-Location $root
    try { $meta = & $cargo metadata --no-deps --format-version 1 --locked 2>$null; $code = $LASTEXITCODE } finally { Pop-Location }
    if ($code -ne 0) { throw "cargo metadata failed (exit $code)" }
    $members = @(($meta | ConvertFrom-Json).packages.name)
    return @{ Units = $units; Files = $files; Members = $members }
}

function Invoke-Sweep([string]$Profile, $Live) {
    $profileDir = Join-Path $target $Profile
    $removed = 0
    $build = Join-Path $profileDir 'build'
    if (Test-Path $build) {
        foreach ($pkg in Get-ChildItem $build -Directory) {
            foreach ($unit in Get-ChildItem $pkg.FullName -Directory) {
                if ($Live.Units.ContainsKey("$($pkg.Name)\$($unit.Name)")) { continue }
                # Cargo pre-creates some empty unit folders on every build; they cost nothing
                if (-not (Get-ChildItem $unit.FullName -Recurse -File -Force | Select-Object -First 1)) { continue }
                Remove-Item-Safe $unit.FullName
                $removed++
            }
            if (-not $DryRun -and -not (Get-ChildItem $pkg.FullName -Force)) { Remove-Item -LiteralPath $pkg.FullName -Force }
        }
    }
    # copied outputs (and their .d files) of targets that no longer exist
    $liveStems = @{}
    foreach ($f in $Live.Files.Keys) { if ($f) { $liveStems[[IO.Path]::Combine((Split-Path $f), [IO.Path]::GetFileNameWithoutExtension($f))] = $true } }
    foreach ($dir in @($profileDir, (Join-Path $profileDir 'examples'))) {
        if (-not (Test-Path $dir)) { continue }
        foreach ($f in Get-ChildItem $dir -File -Force) {
            if ($f.Name.StartsWith('.')) { continue }
            $stem = [IO.Path]::Combine($f.DirectoryName, [IO.Path]::GetFileNameWithoutExtension($f.Name))
            if (-not $Live.Files.ContainsKey($f.FullName) -and -not $liveStems.ContainsKey($stem)) { Remove-Item-Safe $f.FullName; $removed++ }
        }
    }
    # Incremental caches (incremental/<crate>-<hash>/, kept for this workspace's own crates only).
    # Their names do not lead to a unit, and every version bump changes all of the workspace's
    # units, leaving a full set of caches behind (1000+ folders, 18 GB within a week). rustc writes
    # a unit's cache while compiling it, and Cargo writes the unit's fingerprint right after
    # (linking is the only step between), so a cache last written within minutes before a live
    # unit's fingerprint belongs to a live unit of that crate; every other cache is stale. The
    # crate is the target name in the fingerprint's file name (test-integration-test-it.json,
    # lib-iv_ops.json, bin-image-viewer.json: crates `it`, `iv_ops`, `image_viewer`).
    $inc = Join-Path $profileDir 'incremental'
    if (Test-Path $inc) {
        $compiled = @{}
        foreach ($key in $Live.Units.Keys) {
            if ($key.Split('\')[0] -notin $Live.Members) { continue }
            foreach ($fp in Get-ChildItem (Join-Path $build "$key\fingerprint") -File -Filter *.json -Force -ErrorAction SilentlyContinue) {
                if ($fp.Name -notmatch '^(?:test-|bench-)?(?:integration-test-|lib-|bin-|example-|build-script-)(?<name>.+)\.json$') { continue }
                $crate = $Matches.name -replace '-', '_'
                if (-not $compiled.ContainsKey($crate)) { $compiled[$crate] = [Collections.Generic.List[datetime]]::new() }
                $compiled[$crate].Add($fp.LastWriteTime)
            }
        }
        foreach ($d in Get-ChildItem $inc -Directory) {
            $times = $compiled[($d.Name -replace '-[^-]+$', '')]
            $newest = Get-ChildItem $d.FullName -Recurse -File -Force -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
            $live = $times -and $newest -and ($times | Where-Object {
                    $gap = ($_ - $newest.LastWriteTime).TotalMinutes; $gap -ge -1 -and $gap -le 5 } | Select-Object -First 1)
            if (-not $live) { Remove-Item-Safe $d.FullName; $removed++ }
        }
    }
    return $removed
}

$all = @('--workspace', '--all-targets')
try {
    if (Test-Path (Join-Path $target 'debug')) {
        $commands = [System.Collections.Generic.List[string[]]]::new()
        foreach ($sub in 'build', 'clippy', 'check') { $commands.Add([string[]](@($sub) + $all)) }
        $live = Get-LiveSet 'debug' $commands
        $n = Invoke-Sweep 'debug' $live
        "debug: $($live.Units.Count) live units, $n stale items $(if ($DryRun) { 'found' } else { 'deleted' })"
    }
    $release = Join-Path $target 'release'
    if (Test-Path $release) {
        if ($IncludeRelease) {
            $commands = [System.Collections.Generic.List[string[]]]::new()
            $commands.Add([string[]]@('build', '--release', '--workspace'))
            $live = Get-LiveSet 'release' $commands
            $n = Invoke-Sweep 'release' $live
            "release: $($live.Units.Count) live units, $n stale items $(if ($DryRun) { 'found' } else { 'deleted' })"
        } else {
            $newest = Get-ChildItem $release -Recurse -File -Force -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if (-not $newest -or $newest.LastWriteTime -lt (Get-Date).AddDays(-$StaleDays)) {
                Remove-Item-Safe $release; "release: unused for $StaleDays days, deleted"
            } else {
                "release: kept (used within $StaleDays days; -IncludeRelease sweeps it)"
            }
        }
    }
    $tmp = Join-Path $target 'tmp'
    if (Test-Path $tmp) {
        Get-ChildItem $tmp -Force | Where-Object { $_.LastWriteTime -lt (Get-Date).AddDays(-1) } | ForEach-Object { Remove-Item-Safe $_.FullName }
    }
} catch {
    "skipped: $($_.Exception.Message); nothing was deleted from the profile that failed"
    exit 2
}

$after = Show-Status 'after:  '
$after[0]
exit (Test-Limits $after[1])
