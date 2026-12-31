<#
.SYNOPSIS
Writes THIRD-PARTY-NOTICES.txt: the license of every package built into the release executables,
with the license texts, read from Cargo.lock and the local Cargo registry. No extra tools.

.DESCRIPTION
The packages are those `cargo metadata` resolves for x86_64-pc-windows-msvc, reached from the
crates of the two executables and the thumbnail DLL (iv-win, iv-cli, iv-thumb) through normal
dependencies only: build scripts, proc macros and dev-dependencies run on the build machine and are
not part of the binaries. Our own workspace crates are left out.

For each package the texts are the license files in its registry folder (LICENSE*, COPYING*,
NOTICE*, PATENTS*, COPYRIGHT*, UNLICENSE*), also in a `vendor` or `third_party` subfolder for
vendored C code (libwebp-sys), plus the file named by `license-file`. A package that ships none
gets the standard text of a license it offers (MIT/BSD with its authors as the copyright holders,
or a text from the Rust toolchain's share/doc/rust/licenses). Identical texts are printed once,
with every package that uses them.

The Rust standard library is linked in too: its notices (COPYRIGHT-library.html from the toolchain)
are copied next to the output as RUST-STD-COPYRIGHT.html.

Fails (exit 1) when a package declares a license outside the allow-list below or has no text at
all, so a new dependency with a new license is looked at before it ships.

.EXAMPLE
pwsh -File scripts/notices.ps1 -Out target/dist/THIRD-PARTY-NOTICES.txt
#>
param(
    [Parameter(Mandatory)][string]$Out,
    [string]$Target = 'x86_64-pc-windows-msvc'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent

# Licenses accepted for code inside the executables. MPL-2.0 is file-level copyleft: unmodified
# use is fine, recipients must be told where the source is (the "Source" line of each package).
$allowed = @(
    'MIT', 'MIT-0', 'Apache-2.0', 'BSD-2-Clause', 'BSD-3-Clause', '0BSD', 'Zlib', 'ISC',
    'Unicode-3.0', 'Unicode-DFS-2016', 'Unlicense', 'CC0-1.0', 'BSL-1.0', 'MPL-2.0', 'LLVM-exception'
)
$executableCrates = @('iv-win', 'iv-cli', 'iv-thumb')
$licenseFile = '^(LICEN[CS]E|COPYING|NOTICE|PATENTS|COPYRIGHT|UNLICENSE)([-._].*)?$'

$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$rustc = (Get-Command rustc -ErrorAction SilentlyContinue).Source
if (-not $rustc) { $rustc = Join-Path $env:USERPROFILE '.cargo\bin\rustc.exe' }

Push-Location $root
try {
    $json = & $cargo metadata --format-version 1 --locked --filter-platform $Target
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed (exit $LASTEXITCODE)" }
} finally { Pop-Location }
$meta = $json | ConvertFrom-Json -Depth 64
$sysroot = (& $rustc --print sysroot).Trim()
$rustDoc = Join-Path $sysroot 'share\doc\rust'
$rustVersion = (& $rustc --version).Trim()

$packages = @{}
foreach ($p in $meta.packages) { $packages[$p.id] = $p }
$nodes = @{}
foreach ($n in $meta.resolve.nodes) { $nodes[$n.id] = $n }

function Test-ProcMacro($p) { return [bool]($p.targets | Where-Object { $_.kind -contains 'proc-macro' }) }

# walk normal dependency edges from the executables' crates
$shipped = @{}
$queue = [System.Collections.Generic.Queue[string]]::new()
foreach ($p in $meta.packages | Where-Object { $_.name -in $executableCrates -and $null -eq $_.source }) { $queue.Enqueue($p.id) }
if ($queue.Count -ne $executableCrates.Count) { throw "workspace crates $($executableCrates -join ', ') not found" }
while ($queue.Count) {
    $id = $queue.Dequeue()
    if ($shipped.ContainsKey($id)) { continue }
    $shipped[$id] = $true
    foreach ($dep in $nodes[$id].deps) {
        if (-not ($dep.dep_kinds | Where-Object { $null -eq $_.kind })) { continue }
        if (Test-ProcMacro $packages[$dep.pkg]) { continue }
        $queue.Enqueue($dep.pkg)
    }
}

# the license identifiers of an SPDX expression ("MIT/Apache-2.0" is the old spelling of OR)
function Get-LicenseIds([string]$expr) {
    return @(($expr -replace '[()]', ' ' -replace '/', ' OR ') -split '\s+' |
        Where-Object { $_ -and $_ -notin 'AND', 'OR', 'WITH' } | Select-Object -Unique)
}

# standard texts for a package that ships no license file
function Get-StandardText([string]$id, $p) {
    $holders = if ($p.authors) { ($p.authors | ForEach-Object { $_ -replace '\s*<[^>]*>', '' }) -join ', ' } else { "the $($p.name) authors" }
    switch ($id) {
        'MIT' {
            $t = Get-Content -Raw (Join-Path $rustDoc 'licenses\MIT.txt')
            return $t.Replace('<year> <copyright holders>', $holders)
        }
        'BSD-3-Clause' {
            return @"
Copyright (c) $holders

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
"@
        }
        default {
            $file = Join-Path $rustDoc "licenses\$id.txt"
            if (Test-Path $file) {
                $t = Get-Content -Raw $file
                return $t.Replace('<year> <owner>', $holders).Replace('<copyright notice>', "Copyright (c) $holders")
            }
            return $null
        }
    }
}

function Get-Normalized([string]$text) {
    return (($text -replace "`r`n", "`n" -replace "`r", "`n").TrimStart([char]0xFEFF).Trim()) + "`n"
}

$problems = @()
$rows = @()
# normalized text -> list of "package version (file)"
$texts = [ordered]@{}
# in name order, so the same Cargo.lock always gives the same file
foreach ($id in ($shipped.Keys | Sort-Object { $packages[$_].name }, { $packages[$_].version })) {
    $p = $packages[$id]
    if ($id -in $meta.workspace_members) { continue } # our own crates
    $label = "$($p.name) $($p.version)"
    $expr = $p.license
    if (-not $expr -and -not $p.license_file) { $problems += "$label declares no license"; continue }
    if ($expr) {
        $bad = @(Get-LicenseIds $expr | Where-Object { $_ -notin $allowed })
        if ($bad) { $problems += "$label is licensed $expr ($($bad -join ', ') not in the allow-list of scripts/notices.ps1)"; continue }
    }
    $dir = Split-Path $p.manifest_path
    # the package's own license: its files, or the file `license-file` names
    $own = @(Get-ChildItem $dir -File | Where-Object { $_.Name -match $licenseFile })
    if ($p.license_file) {
        $named = Join-Path $dir $p.license_file
        if (Test-Path $named) { $own += Get-Item $named } else { $problems += "$label names license-file $($p.license_file), which is not in the package" }
    }
    # licenses of C code vendored inside it
    $vendored = @()
    foreach ($sub in 'vendor', 'third_party') {
        $folder = Join-Path $dir $sub
        if (Test-Path $folder) { $vendored += @(Get-ChildItem $folder -File | Where-Object { $_.Name -match $licenseFile }) }
    }
    $entries = @()
    foreach ($f in @(@($own) + @($vendored) | Sort-Object FullName -Unique)) {
        $entries += @{ Name = $f.FullName.Substring($dir.Length + 1).Replace('\', '/'); Text = Get-Content -Raw -Encoding utf8 $f.FullName }
    }
    if (-not $own) {
        # no file of its own: the standard text of the first license it offers that we have
        $standard = $null
        foreach ($lid in Get-LicenseIds $expr) {
            $t = Get-StandardText $lid $p
            if ($t) { $standard = @{ Name = "$lid (standard text; the package ships no license file)"; Text = $t }; break }
        }
        if (-not $standard) { $problems += "$label ($expr) ships no license file and no standard text is known"; continue }
        $entries += $standard
    }
    foreach ($e in $entries) {
        if (-not $e.Text -or -not $e.Text.Trim()) { continue }
        $key = Get-Normalized $e.Text
        if (-not $texts.Contains($key)) { $texts[$key] = [System.Collections.Generic.List[string]]::new() }
        $texts[$key].Add("$label ($($e.Name))")
    }
    $source = if ($p.repository) { $p.repository } else { "https://crates.io/crates/$($p.name)" }
    # a package patched in vendor/ (it has no registry source)
    if ($null -eq $p.source) { $source += " (changed: see vendor/$($p.name) of the image-viewer source)" }
    $rows += [pscustomobject]@{ Name = $p.name; Version = $p.version; License = $(if ($expr) { $expr } else { "see $($p.license_file)" }); Source = $source }
}

# C and C++ libraries compiled into the executables from the source of a build dependency, which
# the walk above (normal dependencies only) does not reach: crates/iv-libjxl/build.rs builds
# libjxl, and the libraries libjxl bundles, from the source in the jpegxl-src package.
$nativeLibraries = @(
    @{ Name = 'libjxl'; License = 'BSD-3-Clause'; Source = 'https://github.com/libjxl/libjxl'; Folder = 'libjxl' }
    @{ Name = 'highway'; License = 'Apache-2.0 OR BSD-3-Clause'; Source = 'https://github.com/google/highway'; Folder = 'libjxl/third_party/highway' }
    @{ Name = 'brotli'; License = 'MIT'; Source = 'https://github.com/google/brotli'; Folder = 'libjxl/third_party/brotli' }
    @{ Name = 'skcms'; License = 'BSD-3-Clause'; Source = 'https://skia.googlesource.com/skcms'; Folder = 'libjxl/third_party/skcms' }
)
if ($meta.packages | Where-Object { $_.name -eq 'iv-libjxl' -and $null -eq $_.source }) {
    # the one iv-libjxl depends on: gamut-jxl-sys pins an older one, which is never compiled in
    $libjxlCrate = $meta.packages | Where-Object { $_.name -eq 'iv-libjxl' -and $null -eq $_.source }
    $jpegxlSrc = @($nodes[$libjxlCrate.id].deps | ForEach-Object { $packages[$_.pkg] } | Where-Object { $_.name -eq 'jpegxl-src' })
    if ($jpegxlSrc.Count -ne 1) { $problems += "iv-libjxl builds libjxl from jpegxl-src, but depends on $($jpegxlSrc.Count) of it" }
    else {
        $base = Split-Path $jpegxlSrc[0].manifest_path
        foreach ($lib in $nativeLibraries) {
            $label = "$($lib.Name) (C/C++, from jpegxl-src $($jpegxlSrc[0].version))"
            $bad = @(Get-LicenseIds $lib.License | Where-Object { $_ -notin $allowed })
            if ($bad) { $problems += "$label is licensed $($lib.License) ($($bad -join ', ') not in the allow-list)"; continue }
            $folder = Join-Path $base $lib.Folder
            $files = @(Get-ChildItem $folder -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match $licenseFile })
            if (-not $files) { $problems += "$label has no license file in $folder"; continue }
            foreach ($f in $files | Sort-Object Name) {
                $key = Get-Normalized (Get-Content -Raw -Encoding utf8 $f.FullName)
                if (-not $texts.Contains($key)) { $texts[$key] = [System.Collections.Generic.List[string]]::new() }
                $texts[$key].Add("$label ($($lib.Folder)/$($f.Name))")
            }
            $rows += [pscustomobject]@{ Name = $lib.Name; Version = "(libjxl $($jpegxlSrc[0].version))"; License = $lib.License; Source = $lib.Source }
        }
    }
}

if ($problems) {
    $problems | Sort-Object | ForEach-Object { Write-Host "notices: $_" }
    Write-Host "notices: $($problems.Count) package(s) need attention; nothing written"
    exit 1
}

$rows = $rows | Sort-Object Name, { [string]$_.Version }
$version = ($meta.packages | Where-Object { $_.name -eq 'iv-win' -and $null -eq $_.source }).version
$nl = "`n"
$sb = [System.Text.StringBuilder]::new()
$rule = '=' * 78
[void]$sb.Append("image-viewer $version - third-party notices$nl$nl")
[void]$sb.Append("image-viewer.exe, iv.exe and image_viewer_thumbs.dll contain the open-source packages listed$nl")
[void]$sb.Append("below (Rust crates from crates.io, built from the versions in Cargo.lock, and the C/C++ libraries$nl")
[void]$sb.Append("libjxl, highway, brotli and skcms, built from the libjxl source in the jpegxl-src crate), and the$nl")
[void]$sb.Append("Rust standard library, whose notices are in RUST-STD-COPYRIGHT.html. Each package keeps its own$nl")
[void]$sb.Append("license; the license texts follow the list. Source code of every package is available at the$nl")
[void]$sb.Append("address given for it, and of every crate at https://crates.io/crates/<name>/<version>.$nl$nl")
[void]$sb.Append("Compiler: $rustVersion$nl$nl")
[void]$sb.Append("이 프로그램(image-viewer.exe, iv.exe, image_viewer_thumbs.dll)에는 아래의 오픈 소스 패키지와$nl")
[void]$sb.Append("Rust 표준 라이브러리가 들어 있습니다. 각 패키지의 라이선스 전문은 목록 뒤에 있습니다.$nl$nl")
[void]$sb.Append("$rule$nl" + "Packages ($($rows.Count))$nl$rule$nl$nl")
$w = ($rows | ForEach-Object { "$($_.Name) $($_.Version)".Length } | Measure-Object -Maximum).Maximum
foreach ($r in $rows) {
    [void]$sb.Append(("{0,-$w}  {1}$nl{2,-$w}  Source: {3}$nl" -f "$($r.Name) $($r.Version)", $r.License, '', $r.Source))
}
[void]$sb.Append("$nl$rule$nl" + "License texts ($($texts.Count) distinct)$nl$rule$nl")
foreach ($key in $texts.Keys) {
    [void]$sb.Append("$nl$('-' * 78)$nl")
    foreach ($user in ($texts[$key] | Sort-Object)) { [void]$sb.Append("Used by: $user$nl") }
    [void]$sb.Append("$('-' * 78)$nl$nl")
    [void]$sb.Append($key)
}

$outFull = [IO.Path]::GetFullPath($Out, (Get-Location).Path)
New-Item -ItemType Directory -Force (Split-Path $outFull) | Out-Null
[IO.File]::WriteAllText($outFull, $sb.ToString().Replace("`n", "`r`n"), [Text.UTF8Encoding]::new($false))
$std = Join-Path $rustDoc 'COPYRIGHT-library.html'
if (-not (Test-Path $std)) { Write-Host "notices: $std not found (the rustc component installs it)"; exit 1 }
Copy-Item $std (Join-Path (Split-Path $outFull) 'RUST-STD-COPYRIGHT.html') -Force
"notices: $($rows.Count) packages, $($texts.Count) distinct license texts -> $outFull"
