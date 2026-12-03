# Native Windows CI smoke. A fresh profile gives the login task its own name.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$base = Join-Path $env:RUNNER_TEMP ('CodeAny server ' + [guid]::NewGuid())
$env:CODEANY_INSTALL_DIR = Join-Path $base "install path"
$env:CODEANY_HOME = Join-Path $base "data path"
$env:CODEANY_VERSION = (cargo pkgid --locked) -replace '.*[#@]', ''
$release = New-Item -ItemType Directory -Path (Join-Path $base "releases\$env:CODEANY_VERSION") -Force
Copy-Item target/packages/* $release
# Use the actual installer with local release artifacts.
function Invoke-WebRequest($Uri, $OutFile, [switch]$UseBasicParsing) {
    $local = Join-Path $base ([uri]$Uri).AbsolutePath.TrimStart('/')
    Copy-Item -LiteralPath $local -Destination $OutFile
}
function Wait-ServiceReady($exe) {
    for ($i=0; $i -lt 100; $i++) {
        if ((& $exe service probe 2>$null) -eq $env:CODEANY_VERSION -and $LASTEXITCODE -eq 0) { return }
        Start-Sleep -Milliseconds 150
    }
    throw 'CodeAny did not become ready.'
}
$env:CODEANY_CDN = 'https://test.invalid'
$exe = Join-Path $env:CODEANY_INSTALL_DIR 'codeany.exe'
try {
    & ./packaging/scripts/headless-codeany/install.ps1
    if ((& $exe --version) -ne "codeany $env:CODEANY_VERSION") { throw 'Install failed.' }
    # A different executable with the same PE image simulates an older build.
    $file = [IO.File]::Open($exe, 'Append', 'Write')
    try { $file.WriteByte(0) } finally { $file.Dispose() }
    $old = Start-Process $exe -ArgumentList 'serve' -WindowStyle Hidden -PassThru
    Wait-ServiceReady $exe
    & $exe service install
    if ($LASTEXITCODE -ne 0 -or (& $exe service status) -notcontains 'service: installed') { throw 'Registration failed.' }
    & ./packaging/scripts/headless-codeany/install.ps1
    if (-not $old.WaitForExit(10000)) { throw 'Old process still holds the image.' }
    Wait-ServiceReady $exe
    if ((Get-FileHash $exe).Hash -ne (Get-FileHash target/release/codeany.exe).Hash) { throw 'Upgrade failed.' }
    # The UI passes its invitation to the downloaded script block. An invalid
    # invitation must fail on a healthy service without claiming success.
    $installer = [scriptblock]::Create((Get-Content -Raw packaging/scripts/headless-codeany/install.ps1))
    $rejected = $false
    try { & $installer -Enrollment '{}' } catch { $rejected = $_.Exception.Message -match 'connect this server' }
    if (-not $rejected) { throw 'An invalid script invitation was accepted.' }
    Wait-ServiceReady $exe
    $badArchive = Get-ChildItem $release -Filter '*.tar.gz'
    [IO.File]::AppendAllText($badArchive.FullName, 'bad checksum')
    $rejected = $false
    try { & ./packaging/scripts/headless-codeany/install.ps1 } catch { $rejected = $_.Exception.Message -match 'checksum' }
    if (-not $rejected) { throw 'A bad archive was accepted.' }
    Wait-ServiceReady $exe
} finally {
    if (Test-Path $exe) { & $exe service uninstall }
    Remove-Item -LiteralPath $base -Force -Recurse
}
