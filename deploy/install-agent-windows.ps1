# Run from a normal Windows PowerShell session after building the release binary.
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidatePattern('^[A-Za-z0-9.-]+:[0-9]{1,5}$')]
    [string]$Gateway,
    [string]$Binary
)
$ErrorActionPreference = 'Stop'
if (!$Binary) { $Binary = Join-Path $PSScriptRoot '..\target\release\penatia-agent.exe' }
$port = [int]$Gateway.Split(':')[1]
if ($port -lt 1 -or $port -gt 65535) { throw 'Invalid port' }
$dir = Join-Path $env:LOCALAPPDATA 'penatia-agent'
$exe = Join-Path $dir 'penatia-agent.exe'
$runner = Join-Path $dir 'run.ps1'
$task = 'Penatia Agent'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (!(Test-Path -LiteralPath $Binary -PathType Leaf)) { throw "Build the release binary first: $Binary" }
if (Get-Process -Name penatia-agent -ErrorAction SilentlyContinue | Where-Object Path -eq $exe) {
    throw 'Stop the installed agent and its launcher before upgrading.'
}
New-Item -ItemType Directory -Path $dir -Force | Out-Null
if ((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
    throw 'Invalid install directory'
}
$acl = [Security.AccessControl.DirectorySecurity]::new()
$acl.SetAccessRuleProtection($true, $false)
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
    $identity.User,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
[IO.Directory]::SetAccessControl($dir, $acl)
Copy-Item -LiteralPath $Binary -Destination $exe -Force

# Keep stderr as raw UTF-8. The agent handles TCP retries itself.
@'
$env:PENATIA_GATEWAY = '__GATEWAY__'
Set-Location -LiteralPath $PSScriptRoot
while ($true) {
    & "$env:SystemRoot\System32\cmd.exe" /d /c '.\penatia-agent.exe >>agent.log 2>&1'
    Start-Sleep -Seconds 15
}
'@.Replace('__GATEWAY__', $Gateway) | Set-Content -LiteralPath $runner -Encoding UTF8

$ps = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$arguments = '-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy RemoteSigned -File "' + $runner + '"'
$action = New-ScheduledTaskAction -Execute $ps -Argument $arguments -WorkingDirectory $dir
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
$principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 10 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew
$definition = New-ScheduledTask -Action $action -Trigger $trigger -Principal $principal -Settings $settings
$xml = Join-Path $dir 'task.xml'
Export-ScheduledTask -InputObject $definition | Set-Content -LiteralPath $xml -Encoding Unicode
schtasks.exe /Create /TN $task /XML $xml /F
if ($LASTEXITCODE) { throw 'Could not register the logon task' }
schtasks.exe /Run /TN $task
if ($LASTEXITCODE) { throw 'Task registered but failed to start' }
Write-Output "Scheduled task: $task"
Write-Output "Log: $dir\agent.log"
Start-Sleep -Seconds 5
if (!(Get-Process -Name penatia-agent -ErrorAction SilentlyContinue | Where-Object Path -eq $exe)) {
    throw 'Agent exited during startup. See agent.log for details.'
}
