# Verify that a Windows PE binary has no dynamic dependency on VC++ Redistributable DLLs.
param(
    [Parameter(Mandatory = $true)]
    [string]$Path
)

$ErrorActionPreference = 'Stop'

$resolved = (Resolve-Path -LiteralPath $Path).Path
$bytes = [System.IO.File]::ReadAllBytes($resolved)

if ($bytes.Length -lt 0x40 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5A4D) {
    throw "$Path is not a valid PE file (missing MZ header)."
}

$peOffset = [int][BitConverter]::ToUInt32($bytes, 0x3C)
if ($peOffset + 24 -gt $bytes.Length -or [BitConverter]::ToUInt32($bytes, $peOffset) -ne 0x00004550) {
    throw "$Path is not a valid PE file (missing PE signature)."
}

$coffOffset = $peOffset + 4
$numSections = [int][BitConverter]::ToUInt16($bytes, $coffOffset + 2)
$optHeaderSize = [int][BitConverter]::ToUInt16($bytes, $coffOffset + 16)
$optOffset = $coffOffset + 20
$magic = [BitConverter]::ToUInt16($bytes, $optOffset)

if ($magic -eq 0x010B) {
    $imageBase = [uint64][BitConverter]::ToUInt32($bytes, $optOffset + 28)
    $numRvaAndSizes = [int][BitConverter]::ToUInt32($bytes, $optOffset + 92)
    $dataDirOffset = $optOffset + 96
} elseif ($magic -eq 0x020B) {
    $imageBase = [BitConverter]::ToUInt64($bytes, $optOffset + 24)
    $numRvaAndSizes = [int][BitConverter]::ToUInt32($bytes, $optOffset + 108)
    $dataDirOffset = $optOffset + 112
} else {
    throw ("Unsupported PE optional header magic: 0x{0:X4}" -f $magic)
}

$sections = @()
$secTableOffset = $optOffset + $optHeaderSize
for ($i = 0; $i -lt $numSections; $i++) {
    $s = $secTableOffset + ($i * 40)
    $sections += [pscustomobject]@{
        VirtualSize = [uint64][BitConverter]::ToUInt32($bytes, $s + 8)
        VirtualAddr = [uint64][BitConverter]::ToUInt32($bytes, $s + 12)
        RawSize     = [uint64][BitConverter]::ToUInt32($bytes, $s + 16)
        RawPtr      = [uint64][BitConverter]::ToUInt32($bytes, $s + 20)
    }
}

function Convert-RvaToOffset([uint64]$rva) {
    foreach ($sec in $sections) {
        $span = [Math]::Max($sec.VirtualSize, $sec.RawSize)
        if ($rva -ge $sec.VirtualAddr -and $rva -lt ($sec.VirtualAddr + $span)) {
            $delta = $rva - $sec.VirtualAddr
            if ($delta -lt $sec.RawSize) {
                return [int]($sec.RawPtr + $delta)
            }
        }
    }
    return -1
}

function Read-AsciiZ([int]$offset) {
    if ($offset -lt 0 -or $offset -ge $bytes.Length) { return $null }
    $end = $offset
    while ($end -lt $bytes.Length -and $bytes[$end] -ne 0) {
        $end++
    }
    return [System.Text.Encoding]::ASCII.GetString($bytes, $offset, $end - $offset)
}

$dlls = [System.Collections.Generic.List[string]]::new()

# Data Directory 1: Import Table (IMAGE_IMPORT_DESCRIPTOR, 20 bytes each)
if ($numRvaAndSizes -gt 1) {
    $importRva = [uint64][BitConverter]::ToUInt32($bytes, $dataDirOffset + (1 * 8))
    if ($importRva -ne 0) {
        $off = Convert-RvaToOffset $importRva
        while ($off -ge 0 -and ($off + 20) -le $bytes.Length) {
            $oft = [BitConverter]::ToUInt32($bytes, $off)
            $ts  = [BitConverter]::ToUInt32($bytes, $off + 4)
            $fc  = [BitConverter]::ToUInt32($bytes, $off + 8)
            $nameRva = [uint64][BitConverter]::ToUInt32($bytes, $off + 12)
            $ft  = [BitConverter]::ToUInt32($bytes, $off + 16)
            if ($oft -eq 0 -and $ts -eq 0 -and $fc -eq 0 -and $nameRva -eq 0 -and $ft -eq 0) { break }
            if ($nameRva -ne 0) {
                $name = Read-AsciiZ (Convert-RvaToOffset $nameRva)
                if ($name) { $dlls.Add($name) }
            }
            $off += 20
        }
    }
}

# Data Directory 13: Delay Import Descriptor (IMAGE_DELAYLOAD_DESCRIPTOR, 32 bytes each)
if ($numRvaAndSizes -gt 13) {
    $delayRva = [uint64][BitConverter]::ToUInt32($bytes, $dataDirOffset + (13 * 8))
    if ($delayRva -ne 0) {
        $off = Convert-RvaToOffset $delayRva
        while ($off -ge 0 -and ($off + 32) -le $bytes.Length) {
            $attrs = [BitConverter]::ToUInt32($bytes, $off)
            $nameVal = [uint64][BitConverter]::ToUInt32($bytes, $off + 4)
            if ($nameVal -eq 0) { break }
            $nameRva = if (($attrs -band 1) -ne 0) { $nameVal } elseif ($nameVal -ge $imageBase) { $nameVal - $imageBase } else { $nameVal }
            $name = Read-AsciiZ (Convert-RvaToOffset $nameRva)
            if ($name) { $dlls.Add($name) }
            $off += 32
        }
    }
}

$uniqueDlls = @($dlls | Sort-Object -Unique)
if ($uniqueDlls.Count -eq 0) {
    throw "No imported DLLs found in $Path (PE parsing may have failed)."
}

Write-Host "Imported DLLs for ${Path}:"
foreach ($dll in $uniqueDlls) {
    Write-Host "  $dll"
}

$forbidden = @($uniqueDlls | Where-Object { $_ -match '(?i)^(vcruntime|msvcp|msvcr|concrt|vccorlib|vcomp)\d+.*\.dll$' })
if ($forbidden.Count -gt 0) {
    throw "$Path depends on VC++ Redistributable DLL(s): $($forbidden -join ', ')"
}
