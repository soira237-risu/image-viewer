<#
.SYNOPSIS
Installs, upgrades or removes image-viewer for the current user, from a release zip.

.DESCRIPTION
No administrator rights: everything goes under the current user.

Installing (or upgrading over an earlier install):
1. The files: those next to this script when it is run from an unzipped release (the zip
   carries it); otherwise the release zip: -Zip, or the latest GitHub release (-Version for
   another tag), downloaded with its .sha256 and checked against it. A local zip is checked too
   when its .sha256 is next to it. Run from the install folder itself, it upgrades to the
   latest release.
2. Its files are copied into -Dir (default: the earlier install's folder, else
   %LOCALAPPDATA%\Programs\image-viewer), all of them next to their targets first, so a failure
   leaves the earlier install as it was. A viewer still running from there stops the install.
   The thumbnail DLL may be held by Explorer's thumbnail process (dllhost.exe): the old file is
   then renamed aside, and removed by the next install or the uninstall. Files of the earlier
   install that the release no longer has are removed; install-files.txt lists what is there.
3. The viewer registers itself: "Open with" and Default apps (--register) and Explorer
   thumbnails (--register-thumbnails, unless -NoThumbnails).
4. A Start menu shortcut, and an entry in Settings > Apps > Installed apps whose Uninstall runs
   this script (copied into -Dir) with -Uninstall.
5. Settings > Default apps opens on the viewer's page (unless -NoDefaultApps): Windows lets only
   the user pick the default program, with its "Set default" button.

-Uninstall undoes all of that: it removes the files the install put in the folder (never other
files; the folder only when it is left empty), and the registration only when it points into the
folder. Settings and logs stay unless -RemoveSettings.

Runs on Windows PowerShell 5.1 and PowerShell 7.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File install.ps1                 # in an unzipped release: that one; elsewhere: the latest
powershell -ExecutionPolicy Bypass -File install.ps1 -Version v0.10.0
powershell -ExecutionPolicy Bypass -File install.ps1 -Zip image-viewer-0.10.0-x86_64-windows.zip
powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [string]$Zip,
    [string]$Version,
    # default: where an earlier install went (its Installed apps entry), else
    # %LOCALAPPDATA%\Programs\image-viewer
    [string]$Dir,
    [switch]$NoThumbnails,
    [switch]$NoDefaultApps,
    [switch]$Uninstall,
    [switch]$RemoveSettings,
    # wait for Enter before closing (Installed apps starts the uninstall in a window of its own)
    [switch]$Wait,
    [string]$Repo = 'soira237-risu/image-viewer',
    # for tests: where the shortcut and the Installed apps entry go, and whether the viewer
    # registers itself
    [string]$StartMenu = (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'),
    [string]$AppsKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\image-viewer',
    [switch]$NoRegister
)

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 downloads very slowly while it draws a progress bar
$ProgressPreference = 'SilentlyContinue'
$exeName = 'image-viewer.exe'
$dllName = 'image_viewer_thumbs.dll'
$shortcut = Join-Path $StartMenu 'image-viewer.lnk'
# the list of files an install put in its folder: an upgrade removes those a release dropped, and
# the uninstall removes only these (the folder itself only when nothing else is left in it)
$manifestName = 'install-files.txt'
# what a release zip holds, for installs made before the list existed
$releaseFiles = 'image-viewer.exe', 'iv.exe', 'image_viewer_thumbs.dll', 'install.ps1', 'README.md', 'CHANGELOG.md',
'LICENSE', 'THIRD-PARTY-NOTICES.txt', 'RUST-STD-COPYRIGHT.html'
# the class id of the Explorer thumbnail provider (iv_pipeline::thumbnail::PROVIDER_CLSID)
$thumbClsid = '{d8db828f-95c2-42e9-aeb2-8024b33517f1}'

function Say([string]$Text) { Write-Host "image-viewer: $Text" }
function Done([int]$Code) {
    if ($Wait) { [void](Read-Host 'Press Enter to close') }
    exit $Code
}
function Fail([string]$Text) { Write-Host "image-viewer: $Text" -ForegroundColor Red; Done 1 }

function Get-FullPath([string]$Path) {
    $full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
    # C:\ stays C:\ (C: would be the drive's current folder)
    if ($full.Length -gt [IO.Path]::GetPathRoot($full).Length) { $full.TrimEnd('\') } else { $full }
}

# the registration that points into the install folder: the viewer's --unregister flags remove
# the shared entries whichever copy made them, so another copy's are left alone
function Test-RegisteredHere([string]$Key, [string]$File) {
    $value = (Get-ItemProperty -LiteralPath "HKCU:\Software\Classes\$Key" -ErrorAction SilentlyContinue).'(default)'
    [bool]($value -and $value.IndexOf((Join-Path $Dir $File), [StringComparison]::OrdinalIgnoreCase) -ge 0)
}
function Test-ViewerRegisteredHere { Test-RegisteredHere 'ImageViewer.Image\shell\open\command' $exeName }
function Test-ThumbnailsRegisteredHere { Test-RegisteredHere "CLSID\$thumbClsid\InprocServer32" $dllName }

# the file names the last install put in the folder
function Get-InstalledFiles {
    $list = Join-Path $Dir $manifestName
    if (Test-Path -LiteralPath $list) {
        @(Get-Content -LiteralPath $list | Where-Object { $_ -and $_ -notmatch '[\\/:]' })
    } else {
        $releaseFiles
    }
}

# viewers running from the install folder (their files cannot be replaced or deleted)
function Get-RunningViewers([string]$Folder) {
    $prefix = (Get-FullPath $Folder) + '\'
    @(Get-Process -Name 'image-viewer', 'iv' -ErrorAction SilentlyContinue | Where-Object {
            try { $_.Path -and $_.Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) } catch { $false }
        })
}

# runs the installed viewer with one flag and waits; it is a windowed program, so its exit code
# comes through Start-Process
function Invoke-Viewer([string]$Flag) {
    $exe = Join-Path $Dir $exeName
    $p = Start-Process -FilePath $exe -ArgumentList $Flag -Wait -PassThru -WindowStyle Hidden
    if ($p.ExitCode -ne 0) { throw "$exeName $Flag failed (exit $($p.ExitCode))" }
}

# files renamed aside by an earlier run because Explorer held them, and copies an interrupted
# run left
function Remove-Leftovers([string]$Folder) {
    Get-ChildItem -LiteralPath $Folder -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '\.(old|new)-[0-9a-f]{8}$' } | ForEach-Object {
            try { Remove-Item -LiteralPath $_.FullName -Force } catch { }
        }
}

# copies $Files into the install folder so that a failure leaves the old install as it was:
# every file is copied next to its target first (a full disk stops it there), then each old file
# is renamed aside and the new one renamed into place. Renaming works on the thumbnail DLL that
# Explorer's thumbnail process (dllhost.exe) holds; such an old copy is removed by the next
# install or the uninstall.
function Copy-Files([IO.FileInfo[]]$Files) {
    $id = [Guid]::NewGuid().ToString('N').Substring(0, 8)
    $staged = @()
    try {
        foreach ($f in $Files) {
            $target = Join-Path $Dir $f.Name
            $new = "$target.new-$id"
            Copy-Item -LiteralPath $f.FullName -Destination $new -Force
            $staged += [pscustomobject]@{ New = $new; Target = $target; Old = $null }
        }
        # a release unpacked by Explorer carries the "downloaded from the internet" mark, which
        # would let SmartScreen stop the viewer when it registers itself; the zip's SHA-256 was
        # checked, or the user chose the files
        foreach ($s in $staged) { Unblock-File -LiteralPath $s.New }
        foreach ($s in $staged) {
            if (Test-Path -LiteralPath $s.Target) {
                $s.Old = "$($s.Target).old-$id"
                Move-Item -LiteralPath $s.Target -Destination $s.Old
            }
            Move-Item -LiteralPath $s.New -Destination $s.Target
            $s.New = $null
        }
    } catch {
        # put back what was replaced so far, newest first
        [array]::Reverse($staged)
        foreach ($s in $staged) {
            if ($s.New) { Remove-Item -LiteralPath $s.New -Force -ErrorAction SilentlyContinue }
            if ($s.Old) {
                if (-not $s.New) { Remove-Item -LiteralPath $s.Target -Force -ErrorAction SilentlyContinue }
                Move-Item -LiteralPath $s.Old -Destination $s.Target -ErrorAction SilentlyContinue
            } elseif (-not $s.New) {
                Remove-Item -LiteralPath $s.Target -Force -ErrorAction SilentlyContinue
            }
        }
        throw
    }
    foreach ($s in $staged) {
        if ($s.Old) {
            try {
                Remove-Item -LiteralPath $s.Old -Force
            } catch {
                Say "$(Split-Path $s.Target -Leaf) was in use; the old copy is removed by the next install or uninstall"
            }
        }
    }
}

function Get-ReleaseZip([string]$Work) {
    if ($Zip) {
        $path = Get-FullPath $Zip
        if (-not (Test-Path -LiteralPath $path)) { Fail "$path not found" }
        $sum = "$path.sha256"
        if (Test-Path -LiteralPath $sum) { Test-Sha256 $path $sum } else { Say "no $(Split-Path $sum -Leaf) next to the zip: not checked" }
        return $path
    }
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $api = if ($Version) { "https://api.github.com/repos/$Repo/releases/tags/$Version" } else { "https://api.github.com/repos/$Repo/releases/latest" }
    $headers = @{ 'User-Agent' = 'image-viewer-install'; 'Accept' = 'application/vnd.github+json' }
    $release = Invoke-RestMethod -Uri $api -Headers $headers -UseBasicParsing
    $asset = @($release.assets | Where-Object { $_.name -match '^image-viewer-.*-x86_64-windows\.zip$' }) | Select-Object -First 1
    $sumAsset = @($release.assets | Where-Object { $_.name -eq "$($asset.name).sha256" }) | Select-Object -First 1
    if (-not $asset -or -not $sumAsset) { Fail "release $($release.tag_name) has no zip with a .sha256" }
    $path = Join-Path $Work $asset.name
    $sum = "$path.sha256"
    Say "downloading $($asset.name) ($([Math]::Round($asset.size / 1MB, 1)) MB) from release $($release.tag_name)"
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $path -Headers $headers -UseBasicParsing
    Invoke-WebRequest -Uri $sumAsset.browser_download_url -OutFile $sum -Headers $headers -UseBasicParsing
    Test-Sha256 $path $sum
    return $path
}

function Test-Sha256([string]$Path, [string]$SumFile) {
    $expected = ((Get-Content -LiteralPath $SumFile -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($expected -ne $actual) { Fail "SHA-256 of $(Split-Path $Path -Leaf) is $actual, the release says $expected" }
    Say "SHA-256 checked: $actual"
}

function Install-Viewer {
    $running = Get-RunningViewers $Dir
    if ($running) { Fail "close image-viewer first (running from $Dir, process $($running.Id -join ', '))" }
    $work = Join-Path ([IO.Path]::GetTempPath()) "image-viewer-install-$([Guid]::NewGuid().ToString('N').Substring(0, 8))"
    New-Item -ItemType Directory -Force $work | Out-Null
    try {
        # run from an unzipped release (the zip carries this script): install that folder
        $here = if ($PSScriptRoot) { Get-FullPath $PSScriptRoot } else { '' }
        if (-not $Zip -and -not $Version -and $here -and -not ($here -ieq $Dir) -and (Test-Path -LiteralPath (Join-Path $here $exeName))) {
            $from = $here
            Say "installing the files next to this script ($from)"
        } else {
            $zipPath = Get-ReleaseZip $work
            $unpacked = Join-Path $work 'unpacked'
            Expand-Archive -LiteralPath $zipPath -DestinationPath $unpacked
            # the zip holds one folder, image-viewer-<version>-x86_64-windows
            $exe = @(Get-ChildItem -LiteralPath $unpacked -Recurse -File -Filter $exeName) | Select-Object -First 1
            if (-not $exe) { Fail "$exeName is not in $(Split-Path $zipPath -Leaf)" }
            $from = $exe.DirectoryName
        }
        $files = @(Get-ChildItem -LiteralPath $from -File | Where-Object { $_.Name -ne $manifestName })
        # this script stays with the program: Installed apps runs it to uninstall. A release that
        # carries its own (newer) install.ps1 brings that one instead
        if (-not ($files | Where-Object { $_.Name -eq 'install.ps1' }) -and $PSCommandPath -and
            -not ((Get-FullPath $PSCommandPath) -ieq (Join-Path $Dir 'install.ps1'))) {
            $files += Get-Item -LiteralPath $PSCommandPath
        }
        New-Item -ItemType Directory -Force $Dir | Out-Null
        Remove-Leftovers $Dir
        $before = @(Get-InstalledFiles)
        Copy-Files $files
        $now = @($files.Name)
        if (Test-Path -LiteralPath (Join-Path $Dir 'install.ps1')) { $now += 'install.ps1' }
        $now = @($now | Sort-Object -Unique)
        # files the earlier install had that this release no longer has
        foreach ($name in $before) {
            $path = Join-Path $Dir $name
            if ($now -notcontains $name -and (Test-Path -LiteralPath $path -PathType Leaf)) {
                try { Remove-Item -LiteralPath $path -Force } catch { Say "could not remove the old $name ($($_.Exception.Message))" }
            }
        }
        Set-Content -LiteralPath (Join-Path $Dir $manifestName) -Value $now -Encoding UTF8
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
    $exePath = Join-Path $Dir $exeName
    $version = (Get-Item -LiteralPath $exePath).VersionInfo.ProductVersion
    Say "installed $version in $Dir"

    if (-not $NoRegister) {
        Invoke-Viewer '--register'
        Say 'listed in "Open with" and Settings > Default apps'
        if ($NoThumbnails) {
            if ((Test-Path (Join-Path $Dir $dllName)) -and (Test-ThumbnailsRegisteredHere)) { Invoke-Viewer '--unregister-thumbnails' }
        } elseif (Test-Path (Join-Path $Dir $dllName)) {
            Invoke-Viewer '--register-thumbnails'
            Say 'Explorer thumbnails registered for the formats Windows cannot draw'
        }
    }

    New-Item -ItemType Directory -Force $StartMenu | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($shortcut)
    $link.TargetPath = $exePath
    $link.WorkingDirectory = $Dir
    $link.IconLocation = "$exePath,0"
    $link.Description = 'image-viewer'
    $link.Save()

    $ps = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $sizeKb = [int]((Get-ChildItem -LiteralPath $Dir -File | Measure-Object -Property Length -Sum).Sum / 1KB)
    New-Item -Path $AppsKey -Force | Out-Null
    $values = [ordered]@{
        DisplayName     = 'image-viewer'
        DisplayVersion  = $version
        Publisher       = ($Repo -split '/')[0]
        DisplayIcon     = "$exePath,0"
        InstallLocation = $Dir
        URLInfoAbout    = "https://github.com/$Repo"
        UninstallString = "`"$ps`" -NoProfile -ExecutionPolicy Bypass -File `"$(Join-Path $Dir 'install.ps1')`" -Uninstall -Dir `"$Dir`" -Wait"
    }
    foreach ($k in $values.Keys) { New-ItemProperty -Path $AppsKey -Name $k -Value $values[$k] -PropertyType String -Force | Out-Null }
    foreach ($k in 'NoModify', 'NoRepair') { New-ItemProperty -Path $AppsKey -Name $k -Value 1 -PropertyType DWord -Force | Out-Null }
    New-ItemProperty -Path $AppsKey -Name 'EstimatedSize' -Value $sizeKb -PropertyType DWord -Force | Out-Null
    Say 'Start menu shortcut and Installed apps entry added'

    if (-not $NoDefaultApps -and -not $NoRegister) {
        Start-Process 'ms-settings:defaultapps?registeredAppUser=image-viewer'
        Say 'to make it the default image program, press "Set default" on the Default apps page that opened'
    }
}

function Uninstall-Viewer {
    $running = Get-RunningViewers $Dir
    if ($running) { Fail "close image-viewer first (running from $Dir, process $($running.Id -join ', '))" }
    $exePath = Join-Path $Dir $exeName
    if (-not $NoRegister -and (Test-Path -LiteralPath $exePath)) {
        # only this copy's registration: another copy of the viewer may have registered itself
        $thumbs = Test-ThumbnailsRegisteredHere
        $viewer = Test-ViewerRegisteredHere
        if ($thumbs) { Invoke-Viewer '--unregister-thumbnails' }
        if ($viewer) { Invoke-Viewer '--unregister' }
        if ($thumbs -or $viewer) {
            Say 'removed from "Open with", Default apps and Explorer thumbnails'
        } else {
            Say '"Open with" and Explorer thumbnails point to another copy of the viewer: left as they are'
        }
    }
    if (Test-Path -LiteralPath $shortcut) { Remove-Item -LiteralPath $shortcut -Force }
    if (Test-Path $AppsKey) { Remove-Item -Path $AppsKey -Recurse -Force }
    if (Test-Path -LiteralPath $Dir) {
        # the files the install put there, never anything else the folder holds
        $left = @()
        $names = @(Get-InstalledFiles) + $manifestName
        $ours = @(Get-ChildItem -LiteralPath $Dir -File | Where-Object {
                $names -contains $_.Name -or $_.Name -match '\.(old|new)-[0-9a-f]{8}$'
            })
        foreach ($f in $ours) {
            try {
                Remove-Item -LiteralPath $f.FullName -Force
            } catch {
                # held by Explorer's thumbnail process: moved out of the folder into the temp folder
                try {
                    Move-Item -LiteralPath $f.FullName -Destination (Join-Path ([IO.Path]::GetTempPath()) "$($f.Name).old-$([Guid]::NewGuid().ToString('N').Substring(0, 8))")
                } catch { $left += $f.Name }
            }
        }
        if (@(Get-ChildItem -LiteralPath $Dir -Force).Count -eq 0) {
            try { Remove-Item -LiteralPath $Dir -Force } catch { $left += $Dir }
        } elseif (-not $left) {
            Say "$Dir holds files the install did not put there: the folder is left with them"
        }
        if ($left) { Say "could not remove: $($left -join ', ') (in use; delete it after signing out)" }
    }
    if ($RemoveSettings) {
        foreach ($d in (Join-Path $env:APPDATA 'image-viewer'), (Join-Path $env:LOCALAPPDATA 'image-viewer')) {
            if (Test-Path -LiteralPath $d) { Remove-Item -LiteralPath $d -Recurse -Force }
        }
        Say 'settings and logs removed'
    }
    Say "uninstalled from $Dir"
}

if (-not $Dir) {
    $Dir = Join-Path $env:LOCALAPPDATA 'Programs\image-viewer'
    # an earlier install elsewhere (-Dir): upgrade or remove that one
    $known = (Get-ItemProperty -Path $AppsKey -Name InstallLocation -ErrorAction SilentlyContinue).InstallLocation
    if ($known -and (Test-Path -LiteralPath (Join-Path $known $exeName))) { $Dir = $known }
}
try {
    $Dir = Get-FullPath $Dir
    # the folder is the program's own: its files are replaced and removed
    if ($Dir.Length -le [IO.Path]::GetPathRoot($Dir).Length) { Fail "$Dir is a drive root: give a folder of its own (-Dir)" }
    if ($Uninstall) { Uninstall-Viewer } else { Install-Viewer }
} catch {
    Fail $_.Exception.Message
}
Done 0
