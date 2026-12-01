param([switch]$Reconfigure)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$ClientDir = Split-Path -Parent $PSScriptRoot
$RustClientDir = [IO.Path]::GetFullPath((Join-Path $ClientDir '..\client-rust'))
$Defaults = Get-Content (Join-Path $ClientDir 'setup.defaults.json') -Raw | ConvertFrom-Json
$TaskName = 'cloud-storage-sync'

function Invoke-Checked([string]$Message, [scriptblock]$Command) {
    & $Command
    if ($LASTEXITCODE -ne 0) { throw $Message }
}

function Test-RcloneRemote([string]$Rclone, [string]$RcloneConfig, [string]$Remote) {
    $OldPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $Rclone --config $RcloneConfig lsf $Remote --max-depth 1 1> $null 2> $null
        return $LASTEXITCODE -eq 0
    } finally {
        $ErrorActionPreference = $OldPreference
    }
}

function Merge-AndVerify([string]$Rclone, [string]$RcloneConfig, [string]$Remote, [string]$Root) {
    $Guard = @('--fast-list', '--checkers', '4', '--transfers', '1',
        '--tpslimit', '4', '--tpslimit-burst', '4')
    Invoke-Checked 'Dropbox-to-local merge failed' {
        & $Rclone --config $RcloneConfig copy $Remote $Root --ignore-existing `
            --create-empty-src-dirs @Guard
    }
    Invoke-Checked 'Local-to-Dropbox merge failed' {
        & $Rclone --config $RcloneConfig copy $Root $Remote --ignore-existing `
            --create-empty-src-dirs --dropbox-batch-mode off @Guard
    }
    Invoke-Checked 'Local-to-Dropbox verification failed' {
        & $Rclone --config $RcloneConfig check $Root $Remote --one-way @Guard
    }
    Invoke-Checked 'Dropbox-to-local verification failed' {
        & $Rclone --config $RcloneConfig check $Remote $Root --one-way @Guard
    }
}

$Cargo = (Get-Command cargo -ErrorAction Stop).Source
$Rclone = (Get-Command rclone -ErrorAction Stop).Source
$ConfigDir = Join-Path $env:APPDATA 'cloud-storage-sync'
$Root = Join-Path $HOME 'cloud-storage'
$BinDir = Join-Path $ClientDir 'bin'
New-Item -ItemType Directory -Force $ConfigDir, $Root, $BinDir | Out-Null
& icacls $ConfigDir /inheritance:r /grant:r "${env:USERNAME}:(OI)(CI)F" | Out-Null

$ConfigPath = Join-Path $ConfigDir 'config.json'
$AppKey = [string]$env:DROPBOX_APP_KEY
if ([string]::IsNullOrWhiteSpace($AppKey) -and
    (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) {
    $ExistingConfig = Get-Content $ConfigPath -Raw | ConvertFrom-Json
    $AppKey = [string]$ExistingConfig.dropbox_app_key
}
if ([string]::IsNullOrWhiteSpace($AppKey)) {
    $AppKey = Read-Host 'Dropbox app key'
}
if ([string]::IsNullOrWhiteSpace($AppKey)) {
    throw 'Dropbox app key is required'
}

$LegacyAppKeyPath = Join-Path $ConfigDir 'dropbox-app-key'
$LegacyAppSecretPath = Join-Path $ConfigDir 'dropbox-app-secret'
$TokenPath = Join-Path $ConfigDir 'dropbox-token.json'
$PkceMarker = Join-Path $ConfigDir 'pkce-authorized'
$LegacyCredentials = (Test-Path -LiteralPath $LegacyAppKeyPath) -or
    (Test-Path -LiteralPath $LegacyAppSecretPath)
if ($Reconfigure -or -not (Test-Path -LiteralPath $TokenPath -PathType Leaf) -or
    ($LegacyCredentials -and -not (Test-Path -LiteralPath $PkceMarker -PathType Leaf))) {
    Write-Host 'Dropbox OAuth browser approval will open once for this computer.'
    Push-Location $RustClientDir
    try {
        Invoke-Checked 'Dropbox PKCE authorization failed' {
            & $Cargo run --locked --quiet -- authorize --app-key $AppKey --token $TokenPath
        }
    } finally {
        Pop-Location
    }
    [IO.File]::WriteAllText($PkceMarker, '', [Text.UTF8Encoding]::new($false))
}

$RemoteName = [string]$Defaults.remote_name
$Remote = "${RemoteName}:$($Defaults.remote_root)"
$RcloneConfigPath = Join-Path $ConfigDir 'rclone.conf'
if (-not (Test-Path -LiteralPath $RcloneConfigPath -PathType Leaf)) {
    Invoke-Checked 'Failed to create private rclone config' {
        & $Rclone --config $RcloneConfigPath config create $RemoteName dropbox --non-interactive --no-output
    }
}
$EnvPrefix = ($RemoteName.ToUpperInvariant() -replace '[^A-Z0-9]', '_')
[Environment]::SetEnvironmentVariable(
    "RCLONE_CONFIG_${EnvPrefix}_CLIENT_ID",
    $AppKey,
    'Process'
)
[Environment]::SetEnvironmentVariable(
    "RCLONE_CONFIG_${EnvPrefix}_TOKEN",
    (Get-Content $TokenPath -Raw).Trim(),
    'Process'
)
if (-not (Test-RcloneRemote $Rclone $RcloneConfigPath $Remote)) {
    throw 'Dropbox OAuth token validation failed'
}

$Config = [ordered]@{
    root = $Root
    rclone_path = $Rclone
    rclone_config_path = $RcloneConfigPath
    remote = $Remote
    dropbox_app_key = $AppKey
    dropbox_token_path = $TokenPath
    device_id = $env:COMPUTERNAME.ToLowerInvariant()
    ignored_paths = @('.dropbox', '.dropbox.attr')
}
$ConfigNext = Join-Path $ConfigDir 'config.next.json'
[IO.File]::WriteAllText(
    $ConfigNext,
    ($Config | ConvertTo-Json -Depth 4),
    [Text.UTF8Encoding]::new($false)
)

$ConsoleNext = Join-Path $BinDir 'cloud-storage-sync.next.exe'
$TaskNext = Join-Path $BinDir 'cloud-storage-sync-task.next.exe'
Push-Location $RustClientDir
try {
    Invoke-Checked 'cargo test failed' { & $Cargo test --locked }
    Invoke-Checked 'cargo clippy failed' { & $Cargo clippy --locked --all-targets -- -D warnings }
    Invoke-Checked 'release build failed' { & $Cargo build --release --locked }
    Copy-Item (Join-Path $RustClientDir 'target\release\cloud-storage-sync.exe') $ConsoleNext -Force
    Invoke-Checked 'Windows GUI build failed' {
        & $Cargo build --release --locked --features windows-service
    }
    Copy-Item (Join-Path $RustClientDir 'target\release\cloud-storage-sync.exe') $TaskNext -Force
} finally {
    Pop-Location
}

Write-Host 'Merging disjoint local and Dropbox paths without overwriting either side.'
Merge-AndVerify $Rclone $RcloneConfigPath $Remote $Root

$ExistingTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
$OldTaskStopped = $false
try {
    if ($null -ne $ExistingTask) {
        Disable-ScheduledTask -TaskName $TaskName | Out-Null
        Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        $OldTaskStopped = $true
    }
    Merge-AndVerify $Rclone $RcloneConfigPath $Remote $Root

    $ConsoleBinary = Join-Path $BinDir 'cloud-storage-sync.exe'
    $TaskBinary = Join-Path $BinDir 'cloud-storage-sync-task.exe'
    $StatePath = Join-Path $ConfigDir 'dropbox-state.sqlite'
    $StateNext = Join-Path $ConfigDir 'dropbox-state.next.sqlite'
    Remove-Item $StateNext, "$StateNext-wal", "$StateNext-shm" -Force -ErrorAction SilentlyContinue
    Invoke-Checked 'staged client doctor failed' {
        & $ConsoleNext doctor --config $ConfigNext
    }
    Invoke-Checked 'staged client scan failed' {
        & $ConsoleNext scan --config $ConfigNext
    }
    Invoke-Checked 'staged Dropbox state initialization failed' {
        & $ConsoleNext run --config $ConfigNext --state $StateNext
    }

    $Stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
    if (Test-Path -LiteralPath $ConfigPath) {
        Copy-Item $ConfigPath (Join-Path $ConfigDir "config.before-setup-$Stamp.json")
    }
    if (Test-Path -LiteralPath $StatePath) {
        Copy-Item $StatePath (Join-Path $ConfigDir "dropbox-state.before-setup-$Stamp.sqlite")
    }
    if (Test-Path -LiteralPath $ConsoleBinary) {
        Copy-Item $ConsoleBinary (Join-Path $BinDir "cloud-storage-sync.before-setup-$Stamp.exe")
    }
    if (Test-Path -LiteralPath $TaskBinary) {
        Copy-Item $TaskBinary (Join-Path $BinDir "cloud-storage-sync-task.before-setup-$Stamp.exe")
    }
    Move-Item $ConfigNext $ConfigPath -Force
    Move-Item $StateNext $StatePath -Force
    foreach ($Suffix in '-wal', '-shm') {
        $NextSidecar = "$StateNext$Suffix"
        $StateSidecar = "$StatePath$Suffix"
        if (Test-Path -LiteralPath $NextSidecar) {
            Move-Item $NextSidecar $StateSidecar -Force
        } else {
            Remove-Item $StateSidecar -Force -ErrorAction SilentlyContinue
        }
    }
    Move-Item $ConsoleNext $ConsoleBinary -Force
    Move-Item $TaskNext $TaskBinary -Force
    Invoke-Checked 'client doctor failed' { & $ConsoleBinary doctor }
    Invoke-Checked 'client scan failed' { & $ConsoleBinary scan }
    Invoke-Checked 'Dropbox state verification failed' { & $ConsoleBinary run }

    $Action = New-ScheduledTaskAction -Execute $TaskBinary -Argument 'daemon --quiet' -WorkingDirectory $ClientDir
    $CurrentUser = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $CurrentUser
    $Principal = New-ScheduledTaskPrincipal -UserId $CurrentUser -LogonType Interactive -RunLevel Limited
    $Settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -Hidden
    Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger `
        -Principal $Principal -Settings $Settings -Force | Out-Null
    Enable-ScheduledTask -TaskName $TaskName | Out-Null
    Start-ScheduledTask -TaskName $TaskName
    Start-Sleep -Seconds 3
    $Task = Get-ScheduledTask -TaskName $TaskName
    $Info = Get-ScheduledTaskInfo -TaskName $TaskName
    if ($Task.State -ne 'Running' -or $Info.LastTaskResult -notin 0, 267009) {
        throw "Dropbox daemon task failed to stay running: $($Info.LastTaskResult)"
    }
    $OldTaskStopped = $false
} finally {
    if ($OldTaskStopped -and $null -ne $ExistingTask) {
        Enable-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue | Out-Null
        Start-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    }
}

if ($LegacyCredentials) {
    $Dump = ((& $Rclone config dump) -join "`n") | ConvertFrom-Json
    $RemoteProperty = $Dump.PSObject.Properties[$RemoteName]
    if ($null -ne $RemoteProperty -and $RemoteProperty.Value.type -eq 'dropbox') {
        Invoke-Checked 'Failed to remove legacy rclone credentials' {
            & $Rclone config delete $RemoteName
        }
    }
    Remove-Item $LegacyAppKeyPath, $LegacyAppSecretPath, $PkceMarker `
        -Force -ErrorAction SilentlyContinue
}

Write-Host 'Dropbox direct longpoll synchronization is running.'
