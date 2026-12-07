# Install CodeAny for the current Windows user. CODEANY_VERSION pins a release.
param(
    [switch]$Login,
    [ValidateNotNullOrEmpty()][string]$Enrollment,
    [ValidateNotNullOrEmpty()][string]$PackageCdn
)

& {
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') {
    throw 'CodeAny for Windows requires an x64 machine.'
}
$cdn = if ($PackageCdn) { $PackageCdn.TrimEnd('/') }
    elseif ($env:CODEANY_CDN) { $env:CODEANY_CDN.TrimEnd('/') }
    else { 'https://cdn.codeany.ai' }
$dir = if ($env:CODEANY_INSTALL_DIR) { $env:CODEANY_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'CodeAny\bin' }
$dir = [IO.Path]::GetFullPath($dir)
New-Item -ItemType Directory -Path $dir -Force | Out-Null
# Stage on the destination volume so replacing an existing executable is atomic.
$tmp = New-Item -ItemType Directory -Path (Join-Path $dir ('.install-' + [guid]::NewGuid()))
$destination = Join-Path $dir 'codeany.exe'
$restart = $false
try {
    $manifest = Join-Path $tmp 'manifest'
    $version = $env:CODEANY_VERSION
    if ($version) {
        if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid CodeAny release version.' }
        $url = "$cdn/releases/$version/codeany-server_${version}_windows_x86_64.tar.gz"
        Invoke-WebRequest -UseBasicParsing "$url.sha256" -OutFile $manifest
        $sum = ((Get-Content -LiteralPath $manifest -Raw).Trim() -split '\s+')[0]
    } else {
        Invoke-WebRequest -UseBasicParsing "$cdn/releases/server/latest.txt" -OutFile $manifest
        $index = Get-Content -LiteralPath $manifest -Raw
        $version = [regex]::Match($index, '(?m)^version[ \t]+(\d+\.\d+\.\d+)[ \t]*\r?$').Groups[1].Value
        $line = [regex]::Match($index, '(?m)^windows-x86_64[ \t]+(\S+)[ \t]+([a-fA-F0-9]{64})[ \t]*\r?$')
        if (-not $version -or -not $line.Success) { throw 'The server release has no Windows x64 package.' }
        $url = $line.Groups[1].Value
        $sum = $line.Groups[2].Value
    }
    $archive = Join-Path $tmp 'codeany.tar.gz'
    Invoke-WebRequest -UseBasicParsing $url -OutFile $archive
    if ($sum -notmatch '^[a-fA-F0-9]{64}$' -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sum) {
        throw 'CodeAny download checksum mismatch.'
    }
    tar.exe -xzf $archive -C $tmp codeany.exe
    if ($LASTEXITCODE -ne 0) { throw 'Cannot extract codeany.exe.' }
    $staged = Join-Path $tmp 'codeany.exe'
    if ((& $staged --version) -ne "codeany $version" -or $LASTEXITCODE -ne 0) { throw 'Unexpected CodeAny version.' }
    $lock = [IO.FileStream]::new((Join-Path $dir '.install.lock'), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 4096, [IO.FileOptions]::DeleteOnClose)
    try {
        if (-not [IO.File]::Exists($destination)) {
            [IO.File]::Move($staged, $destination)
        } elseif ((Get-FileHash -LiteralPath $staged).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
            # The private local API checks the owner's executable. A separate
            # desktop installation can stay up throughout this update.
            & $staged service prepare-update $destination
            $restart = $LASTEXITCODE -eq 10
            if (-not $restart -and $LASTEXITCODE -ne 0) { throw 'Cannot stop the previous CodeAny service.' }
            [IO.File]::Replace($staged, $destination, (Join-Path $tmp 'previous.exe'))
        }
        tar.exe -xzf $archive -C $tmp imc.exe 2>$null
        $stagedImc = Join-Path $tmp 'imc.exe'
        if ($LASTEXITCODE -eq 0 -and [IO.File]::Exists($stagedImc)) {
            $destImc = Join-Path $dir 'imc.exe'
            if (-not [IO.File]::Exists($destImc)) {
                [IO.File]::Move($stagedImc, $destImc)
            } elseif ((Get-FileHash -LiteralPath $stagedImc).Hash -ne (Get-FileHash -LiteralPath $destImc).Hash) {
                [IO.File]::Replace($stagedImc, $destImc, (Join-Path $tmp 'previous-imc.exe'))
            }
        }
    } finally {
        try {
            if ($restart) { Start-Process -FilePath $destination -ArgumentList 'serve' -WindowStyle Hidden }
        } finally { $lock.Dispose() }
    }
    Write-Output "Installed $destination ($version)."
    if (($env:Path -split ';') -notcontains $dir) {
        Write-Output "Add $dir to your user PATH to run codeany from a new terminal."
    }
    if ($Login -or $Enrollment) {
        & $destination service install
        if ($LASTEXITCODE -ne 0) { throw 'Could not register the CodeAny service.' }
        $ready = $false
        for ($i = 0; $i -lt 60; $i++) {
            & $destination service probe 2>$null | Out-Null
            if ($LASTEXITCODE -eq 0) { $ready = $true; break }
            Start-Sleep -Seconds 1
        }
        if (-not $ready) { throw 'The CodeAny service did not become ready. Check its logs and retry.' }
        if ($Login) {
            & $destination login
            if ($LASTEXITCODE -ne 0) { throw 'Sign-in did not complete. Run codeany login to try again.' }
        } else {
            # Windows PowerShell 5.1 otherwise encodes native pipes as ASCII.
            $OutputEncoding = [Text.UTF8Encoding]::new($false)
            $Enrollment | & $destination service enroll | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'Could not connect this server. Check the error above and retry.' }
            Write-Output 'Connected. This server will appear in Settings > Devices in CodeAny.'
        }
    } else {
        Write-Output "Run & '$($destination.Replace("'", "''"))' service install to start CodeAny at login, then & '$($destination.Replace("'", "''"))' login to sign in with codeany.ai."
    }
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force
}
}
