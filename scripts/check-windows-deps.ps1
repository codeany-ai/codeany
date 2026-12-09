# Verify that a Windows binary has no dynamic dependency on VC++ Redistributable DLLs.
param(
    [Parameter(Mandatory = $true)]
    [string]$Path
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

if (-not (Test-Path -LiteralPath $Path)) {
    throw "Binary not found: $Path"
}

$dumpbin = Get-Command dumpbin.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source
if (-not $dumpbin) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere)) {
        throw "vswhere.exe not found at $vswhere"
    }
    $vsPath = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1)
    if ($LASTEXITCODE -ne 0 -or -not $vsPath) {
        throw 'Visual Studio C++ tools installation not found.'
    }
    $dumpbin = Get-ChildItem -Path (Join-Path $vsPath 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe') -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending |
        Select-Object -First 1 -ExpandProperty FullName
}
if (-not $dumpbin) {
    throw 'dumpbin.exe not found.'
}

$output = & $dumpbin /nologo /dependents $Path
$output | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "dumpbin failed with exit code $LASTEXITCODE"
}

$forbidden = $output | Select-String -Pattern '(?i)^\s*(vcruntime|msvcp|msvcr|concrt|vccorlib|vcomp)\d+.*\.dll\s*$'
if ($forbidden) {
    $list = ($forbidden | ForEach-Object { $_.Line.Trim() }) -join ', '
    throw "$Path depends on VC++ Redistributable DLL(s): $list"
}
