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

function Wait-ExecutableExit([string]$ExecutablePath, [int]$TimeoutSeconds = 15) {
    $Deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    do {
        $Running = @(Get-CimInstance Win32_Process -Filter "Name = 'cloud-storage-sync-task.exe'" |
            Where-Object { $_.ExecutablePath -eq $ExecutablePath })
        if ($Running.Count -eq 0) { return }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $Deadline)
    throw "Timed out waiting for $ExecutablePath to exit"
}

$Cargo = (Get-Command cargo -ErrorAction Stop).Source
$RcloneCommand = (Get-Command rclone -ErrorAction Stop).Source
$RcloneItem = Get-Item -LiteralPath $RcloneCommand
$RcloneTargets = @($RcloneItem.Target)
if ($RcloneTargets.Count -gt 0) {
    $RcloneTarget = [string]$RcloneTargets[0]
    if (-not [IO.Path]::IsPathRooted($RcloneTarget)) {
        $RcloneTarget = Join-Path $RcloneItem.DirectoryName $RcloneTarget
    }
    $Rclone = [IO.Path]::GetFullPath($RcloneTarget)
} else {
    $Rclone = $RcloneItem.FullName
}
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

$StatePath = Join-Path $ConfigDir 'dropbox-state.sqlite'
$StateNext = Join-Path $ConfigDir 'dropbox-state.next.sqlite'
$FirstInstall = -not (Test-Path -LiteralPath $StatePath -PathType Leaf)
$BootstrapRoot = $null
$ConfigBootstrap = Join-Path $ConfigDir 'config.bootstrap.json'

if ($FirstInstall) {
    try {
        if ($null -ne (Get-ChildItem -LiteralPath $Root -Force | Select-Object -First 1)) {
            throw "First install requires an empty $Root; Dropbox is the initial source of truth."
        }
        $BootstrapRoot = Join-Path $ConfigDir ("initial-download-" + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory $BootstrapRoot | Out-Null
        $BootstrapConfig = [ordered]@{}
        foreach ($Entry in $Config.GetEnumerator()) {
            $BootstrapConfig[$Entry.Key] = $Entry.Value
        }
        $BootstrapConfig.root = $BootstrapRoot
        [IO.File]::WriteAllText(
            $ConfigBootstrap,
            ($BootstrapConfig | ConvertTo-Json -Depth 4),
            [Text.UTF8Encoding]::new($false)
        )
        $Guard = @('--fast-list', '--checkers', '4', '--transfers', '1',
            '--tpslimit', '4', '--tpslimit-burst', '4')
        Write-Host 'Downloading the initial Dropbox tree once.'
        Invoke-Checked 'Initial Dropbox download failed' {
            & $Rclone --config $RcloneConfigPath copy $Remote $BootstrapRoot `
                --create-empty-src-dirs @Guard
        }
        Remove-Item $StateNext, "$StateNext-wal", "$StateNext-shm" `
            -Force -ErrorAction SilentlyContinue
        Invoke-Checked 'staged client doctor failed' {
            & $ConsoleNext doctor --config $ConfigBootstrap
        }
        Invoke-Checked 'initial Dropbox baseline failed' {
            & $ConsoleNext run --config $ConfigBootstrap --state $StateNext
        }
        Remove-Item $ConfigBootstrap -Force
    } catch {
        if ($null -ne $BootstrapRoot -and (Test-Path -LiteralPath $BootstrapRoot)) {
            Remove-Item -LiteralPath $BootstrapRoot -Recurse -Force
        }
        $BootstrapRoot = $null
        Remove-Item $ConfigBootstrap, $StateNext, "$StateNext-wal", "$StateNext-shm" `
            -Force -ErrorAction SilentlyContinue
        throw
    }
} else {
    Invoke-Checked 'staged client doctor failed' {
        & $ConsoleNext doctor --config $ConfigNext
    }
}

$ExistingTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
$OldTaskStopped = $false
$ConsoleBinary = Join-Path $BinDir 'cloud-storage-sync.exe'
$TaskBinary = Join-Path $BinDir 'cloud-storage-sync-task.exe'
try {
    if ($null -ne $ExistingTask) {
        Disable-ScheduledTask -TaskName $TaskName | Out-Null
        Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        $OldTaskStopped = $true
        Wait-ExecutableExit $TaskBinary
    }

    if ($FirstInstall) {
        if ($null -ne (Get-ChildItem -LiteralPath $Root -Force | Select-Object -First 1)) {
            throw 'Sync root changed during initial setup; refusing to overwrite it.'
        }
        Remove-Item -LiteralPath $Root -Force
        Move-Item -LiteralPath $BootstrapRoot -Destination $Root
        $BootstrapRoot = $null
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
    if ($FirstInstall) {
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
    }
    Copy-Item $ConsoleNext $ConsoleBinary -Force
    Copy-Item $TaskNext $TaskBinary -Force
    Remove-Item $ConsoleNext, $TaskNext -Force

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
    if ($null -ne $BootstrapRoot -and (Test-Path -LiteralPath $BootstrapRoot)) {
        Remove-Item -LiteralPath $BootstrapRoot -Recurse -Force
    }
    Remove-Item $ConfigBootstrap -Force -ErrorAction SilentlyContinue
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
