# Called by CodeAny with process-local environment variables. A login task
# belongs to this user and profile, including on a shared Windows computer.
$ErrorActionPreference = 'Stop'
$account = [Security.Principal.WindowsIdentity]::GetCurrent()
$data = $env:CODEANY_TASK_HOME
$sha = [Security.Cryptography.SHA256]::Create()
try {
    $digest = $sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($data.ToUpperInvariant()))
} finally { $sha.Dispose() }
$key = [BitConverter]::ToString($digest, 0, 8).Replace('-', '')
$name = "CodeAny Background $($account.User.Value) $key"
$existing = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue
switch ($env:CODEANY_TASK_ACTION) {
    'status' {
        if ($existing) { 'installed' } else { 'not installed' }
    }
    'remove' {
        if ($existing) { Unregister-ScheduledTask -InputObject $existing -Confirm:$false }
    }
    'remove-owned' {
        if ($existing -and $existing.Actions.Execute -eq $env:CODEANY_TASK_EXE) {
            Unregister-ScheduledTask -InputObject $existing -Confirm:$false
        }
    }
    'install' {
        $exe = $env:CODEANY_TASK_EXE
        # Quote the trailing backslash at a drive root for CommandLineToArgvW.
        $quotedHome = '"' + ($data -replace '(\\+)$', '$1$1') + '"'
        $arguments = "serve --home $quotedHome --background"
        if (-not $existing -or $existing.Actions.Execute -ne $exe -or $existing.Actions.Arguments -ne $arguments) {
            $action = New-ScheduledTaskAction -Execute $exe -Argument $arguments
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $account.Name
            $principal = New-ScheduledTaskPrincipal -UserId $account.Name -LogonType Interactive -RunLevel Limited
            $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
            Register-ScheduledTask -TaskName $name -Description 'CodeAny background service' -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null
        }
        if ($env:CODEANY_TASK_START -eq '1') { Start-ScheduledTask -TaskName $name }
    }
    default { throw 'Unknown CodeAny service action.' }
}
