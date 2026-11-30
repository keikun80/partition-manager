<#
.SYNOPSIS
  End-to-end test of partition-manager on real Windows-formatted exFAT volumes in VHDX files.

.DESCRIPTION
  For each scenario: creates a VHDX, partitions it (GPT or MBR), formats a
  partition as exFAT with Windows, fills it with files (deleting some to leave
  holes) and records SHA-256 hashes.

  Crash scenarios then repeatedly interrupt `extend` at chosen journaled writes
  (using a build with the `fault-injection` feature) and check that:
    - Windows does not mount the half-updated volume as exFAT
    - the partition was not resized
    - `recover` restores it: chkdsk and partition-manager check pass, hashes unchanged

  Finally `extend` runs for real and the script checks:
    - partition-manager check and Windows chkdsk (read-only) pass
    - the partition and volume grew to the end of the free space
    - every file hash is unchanged and the volume is still writable

  Must run in an elevated PowerShell. Journals go to -WorkDir (not on the VHDX).

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\e2e-vhd.ps1
#>
param(
    [string]$WorkDir = (Join-Path $env:TEMP "partition-manager-e2e"),
    [switch]$SkipBuild,
    [switch]$Keep
)

$ErrorActionPreference = "Stop"

$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this script from an elevated (administrator) PowerShell."
}

$root = Split-Path -Parent $PSScriptRoot
if (-not $SkipBuild) {
    Push-Location $root
    try {
        cargo build --release -q
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        cargo build --release -q -p partition-manager --features fault-injection --target-dir target\fi
        if ($LASTEXITCODE -ne 0) { throw "cargo build (fault-injection) failed" }
    } finally { Pop-Location }
}
$Exe = Join-Path $root "target\release\partition-manager.exe"
$FiExe = Join-Path $root "target\fi\release\partition-manager.exe"
foreach ($e in $Exe, $FiExe) { if (-not (Test-Path $e)) { throw "$e not found (build first or drop -SkipBuild)" } }
New-Item -ItemType Directory -Force $WorkDir | Out-Null

# Crash points are indexes of journaled (commit) writes; T = also tear that write in half.
# Writes 0-2 hide the volume and set VolumeDirty; the last 4 rewrite the boot regions.
$scenarios = @(
    @{ Name = "gpt-4k";   Style = "GPT"; VdiskMB = 1024; PartMB = 128; Unit = 4096;
       Crash = @("0", "1", "3T", "5", "7T", "9", "10T", "12") },
    @{ Name = "mbr-32k";  Style = "MBR"; VdiskMB = 4096; PartMB = 256; Unit = 32768; Crash = @() },
    @{ Name = "gpt-512b"; Style = "GPT"; VdiskMB = 512;  PartMB = 64;  Unit = 512;
       Crash = @("2", "4T", "8", "16T", "30") }
)

function Invoke-Diskpart([string[]]$lines) {
    $f = Join-Path $WorkDir "diskpart.txt"
    $lines | Set-Content -Encoding ascii $f
    $out = diskpart /s $f
    if ($LASTEXITCODE -ne 0) { throw "diskpart failed:`n$($out -join "`n")" }
}

# File work uses .NET APIs only: PowerShell's path cmdlets may not know a
# drive letter assigned during this session.
function New-TestFiles([string]$dir, [long]$budget) {
    $rng = [Random]::new(12345)
    $dirs = @("alpha", "alpha\beta", "alpha\beta\gamma", "delta", "a folder with a long name for testing")
    $targets = @($dir)
    foreach ($d in $dirs) { $targets += [IO.Directory]::CreateDirectory([IO.Path]::Combine($dir, $d)).FullName }
    $used = 0L
    $i = 0
    $created = New-Object System.Collections.Generic.List[string]
    while ($used -lt $budget * 0.6) {
        $size = if ($i % 25 -eq 0) { $rng.Next(1MB, 4MB) } else { $rng.Next(0, 96KB) }
        $path = [IO.Path]::Combine($targets[$rng.Next($targets.Count)], ("file_{0:D4}.bin" -f $i))
        $bytes = New-Object byte[] $size
        $rng.NextBytes($bytes)
        [IO.File]::WriteAllBytes($path, $bytes)
        $created.Add($path)
        $used += $size
        $i++
    }
    # Leave holes so later files fragment.
    for ($k = 0; $k -lt $created.Count; $k += 3) { [IO.File]::Delete($created[$k]) }
    for ($k = 0; $k -lt 20; $k++) {
        $bytes = New-Object byte[] ($rng.Next(32KB, 512KB))
        $rng.NextBytes($bytes)
        [IO.File]::WriteAllBytes([IO.Path]::Combine($dir, ("late_{0:D2}.bin" -f $k)), $bytes)
    }
}

# Hashes of the test files (Windows may add "System Volume Information"; ignored).
function Get-Hashes([string]$dir) {
    $h = @{}
    $sha = [Security.Cryptography.SHA256]::Create()
    foreach ($f in [IO.Directory]::GetFiles($dir, "*", [IO.SearchOption]::AllDirectories)) {
        $rel = $f.Substring($dir.Length)
        if ($rel -like "System Volume Information*") { continue }
        $h[$rel] = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($f)))
    }
    $sha.Dispose()
    $h
}

function Get-PartState([int]$disk, [int]$num) {
    Update-HostStorageCache
    $p = Get-Partition -DiskNumber $disk -PartitionNumber $num
    $v = Get-Volume -Partition $p -ErrorAction SilentlyContinue
    [pscustomobject]@{ Partition = $p; Size = $p.Size; Letter = $p.DriveLetter; FileSystem = $v.FileSystem; VolumeSize = $v.Size }
}

# Waits until Windows has remounted the partition as exFAT.
function Wait-ExFat([int]$disk, [int]$num) {
    for ($t = 0; $t -lt 20; $t++) {
        $s = Get-PartState $disk $num
        if ($s.FileSystem -eq "exFAT" -and $s.Letter) { return $s }
        Start-Sleep -Milliseconds 500
    }
    throw "partition was not remounted as exFAT (file system: '$($s.FileSystem)')"
}

# chkdsk, partition-manager check and file hashes.
function Assert-Intact([int]$disk, [int]$num, $before, [string]$when) {
    $s = Wait-ExFat $disk $num
    $letter = "$($s.Letter):"
    $chk = chkdsk $letter
    if ($LASTEXITCODE -ne 0) { throw "chkdsk reported problems $($when):`n$($chk -join "`n")" }
    Write-VolumeCache -DriveLetter $s.Letter
    $out = & $Exe check --disk $disk --part $num
    if ($LASTEXITCODE -ne 0) { throw "partition-manager check failed $($when):`n$($out -join "`n")" }
    $after = Get-Hashes "$letter\"
    $bad = @($before.Keys | Where-Object { $after[$_] -ne $before[$_] })
    if ($bad.Count -gt 0 -or $after.Count -ne $before.Count) {
        throw "file contents changed $($when): $($bad.Count) mismatches, $($before.Count) -> $($after.Count) files"
    }
    $s
}

function Invoke-CrashCycle([int]$disk, [int]$num, [string]$point, $before, [long]$origSize, [string]$journal) {
    # The interrupted run writes to stderr; under "Stop", Windows PowerShell
    # would turn that redirected stderr into a terminating error.
    $ErrorActionPreference = "Continue"
    $n = [int]($point.TrimEnd("T"))
    $extra = @()
    if ($point.EndsWith("T")) { $extra = @("--inject-torn") }
    Remove-Item $journal -ErrorAction SilentlyContinue
    $out = & $FiExe extend --disk $disk --part $num --journal $journal --yes --inject-crash-after $n @extra 2>&1
    if ($LASTEXITCODE -eq 0) {
        Write-Host "  crash point $point is past the last journaled write; extend completed"
        return $true
    }
    if (-not ($out -match "injected crash")) { throw "extend failed for another reason:`n$($out -join "`n")" }
    Start-Sleep -Seconds 1
    $s = Get-PartState $disk $num
    if ($s.Size -ne $origSize) { throw "partition was resized by an interrupted extend" }
    if ($n -gt 0 -and $s.FileSystem -eq "exFAT") { throw "Windows mounted the half-updated volume as exFAT (crash point $point)" }
    $rec = & $Exe recover --disk $disk --part $num --journal $journal --yes 2>&1
    if ($LASTEXITCODE -ne 0) { throw "recover failed at crash point $($point):`n$($rec -join "`n")" }
    Assert-Intact $disk $num $before "after recovering from crash point $point" | Out-Null
    Write-Host ("  crash point {0,-4} fs while interrupted: {1,-6} -> recovered OK" -f $point, $(if ($s.FileSystem) { $s.FileSystem } else { "RAW" }))
    return $false
}

$results = @()
foreach ($s in $scenarios) {
    $name = $s.Name
    Write-Host "`n=== $name ===" -ForegroundColor Cyan
    $vhd = Join-Path $WorkDir "$name.vhdx"
    $journal = Join-Path $WorkDir "$name.jnl"
    Remove-Item $vhd, $journal -ErrorAction SilentlyContinue
    $ok = $false
    try {
        Invoke-Diskpart @("create vdisk file=`"$vhd`" maximum=$($s.VdiskMB) type=expandable", "select vdisk file=`"$vhd`"", "attach vdisk")
        $disk = (Get-DiskImage -ImagePath $vhd | Get-Disk).Number
        Initialize-Disk -Number $disk -PartitionStyle $s.Style
        $part = New-Partition -DiskNumber $disk -Size ($s.PartMB * 1MB) -AssignDriveLetter
        Format-Volume -Partition $part -FileSystem exFAT -AllocationUnitSize $s.Unit -NewFileSystemLabel "E2E" -Confirm:$false -Force | Out-Null
        $num = $part.PartitionNumber
        $st = Get-PartState $disk $num
        $origSize = $st.Size
        $letter = "$($st.Letter):"
        Write-Host "disk $disk partition $num at $letter, $($s.PartMB) MiB, unit $($s.Unit)"

        New-TestFiles "$letter\" ($s.PartMB * 1MB)
        $before = Get-Hashes "$letter\"
        Write-Host "$($before.Count) files written"
        Write-VolumeCache -DriveLetter $st.Letter  # raw reads below must see the metadata
        & $Exe check --disk $disk --part $num | Select-Object -Last 1
        if ($LASTEXITCODE -ne 0) { throw "partition-manager check failed before growing" }

        $grown = $false
        if ($s.Crash.Count -gt 0) { Write-Host "crash/recover cycles:" }
        foreach ($point in $s.Crash) {
            if (Invoke-CrashCycle $disk $num $point $before $origSize $journal) { $grown = $true; break }
        }

        if (-not $grown) {
            Remove-Item $journal -ErrorAction SilentlyContinue
            & $Exe extend --disk $disk --part $num --journal $journal --yes
            if ($LASTEXITCODE -ne 0) { throw "extend failed (exit $LASTEXITCODE)" }
        }

        $st2 = Assert-Intact $disk $num $before "after growing"
        $free = (Get-Disk -Number $disk).LargestFreeExtent
        Write-Host ("partition {0:N0} MiB, volume {1:N0} MiB, remaining free extent {2:N0} MiB" -f ($st2.Size / 1MB), ($st2.VolumeSize / 1MB), ($free / 1MB))
        if ($st2.Size -le $origSize) { throw "partition did not grow" }
        if ($free -gt 1MB) { throw "free space left after the partition: $free bytes" }
        if ($st2.VolumeSize -lt $st2.Size * 0.95) { throw "volume size $($st2.VolumeSize) does not match partition $($st2.Size)" }
        # The volume must still be writable after growing.
        [IO.File]::WriteAllBytes([IO.Path]::Combine("$($st2.Letter):\", "after-grow.bin"), (New-Object byte[] (8MB)))
        $ok = $true
        Write-Host "PASS $name" -ForegroundColor Green
    } catch {
        Write-Host "FAIL $name : $_" -ForegroundColor Red
        Write-Host $_.InvocationInfo.PositionMessage -ForegroundColor DarkGray
    } finally {
        try { Invoke-Diskpart @("select vdisk file=`"$vhd`"", "detach vdisk") } catch { Write-Host "detach failed: $_" }
        if (-not $Keep) { Remove-Item $vhd, $journal -ErrorAction SilentlyContinue }
    }
    $results += [pscustomobject]@{ Scenario = $name; Passed = $ok }
}

$results | Format-Table -AutoSize
if ($results.Passed -contains $false) { exit 1 }
