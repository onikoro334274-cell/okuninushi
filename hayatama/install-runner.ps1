<#
.SYNOPSIS
    Okuninushi CI runner (hayatama) installer for Windows.

.DESCRIPTION
    Installs the CI runner on a Windows machine so it works from a
    single script:

      * Checks for Python 3.10 or later and git. When Python is
        missing or too old it prints how to install it and stops;
        Python is never bundled.
      * Requires a project scope (-Projects). The scope itself is
        enforced on the server side: it is the per-runner project
        list configured on /admin/runners. This installer records
        the list in runner-scope.txt for reference and tells you to
        set (or check) the same list on /admin/runners. There is no
        API to change the server-side registration from here.
      * Stores the runner token in a token file (the token_file
        config key) whose ACL allows only the current user to read
        it (plus SYSTEM when the service mode is chosen; see the
        notes for -Mode). The token value is never printed and
        never written to runner.json or any log.
      * Configures the PowerShell shell (pwsh when present, else
        Windows PowerShell) with a UTF-8 prelude that also sets
        $ErrorActionPreference = 'Stop', and a pass_env default of
        PYTHONUTF8, TMP, TEMP and PATH. Every pass_env entry is
        inherited as a whole value; in particular PATH is passed to
        jobs as the full PATH of the environment the runner was
        started in, never as additions only.
      * Checks the number of waiting jobs (GET /api/v1/ci/pending)
        before installing (when a token file already exists),
        again before starting the runner, and inside the generated
        start-runner.ps1 on every manual start. A non-zero count
        only warns; it never blocks.
      * Verifies the installation with one heartbeat call
        (POST /api/v1/ci/runners/heartbeat). A 401 means the token
        is wrong; on success the server updates the runner's
        last-seen time, which is shown on /admin/runners.
      * Resident modes (-Mode):
          Service       - a real Windows service. No external
                          service wrapper tool is used: the
                          installer generates and compiles a small
                          C# service host with the .NET Framework
                          compiler (csc.exe) that ships with
                          Windows. Constraints: administrator rights
                          are required, csc.exe must exist, the
                          service runs as LocalSystem (so the token
                          file ACL also grants SYSTEM read-only),
                          and the service account's environment is
                          the system one.
          ScheduledTask - a logon scheduled task that starts the
                          runner with no window via wscript.exe and
                          run-hidden.vbs (WScript.Shell Run with
                          window style 0). It does not rely on
                          -WindowStyle Hidden, which can still show
                          a window when the default terminal is
                          Windows Terminal.
          Manual        - no resident registration. Only the
                          start/stop scripts are placed; start the
                          runner when CI should run and stop it
                          afterwards. The windowless start is the
                          same wscript.exe / run-hidden.vbs path as
                          ScheduledTask (double-click
                          run-hidden.vbs); start-runner.ps1 itself
                          launches the runner via CreateNoWindow
                          (pythonw.exe when available) and records
                          its PID in runner.pid; stop-runner.ps1
                          kills only that process tree
                          (taskkill /T by PID).
      * -Uninstall removes what was installed and asks whether the
        token file should be kept or deleted.
      * -DryRun prints everything that would happen and changes
        nothing (no files, no service/task changes, no heartbeat).
      * Idempotent: running it twice with the same arguments ends
        in the same state.

    NOTE: This script was written and statically reviewed on a
    machine without PowerShell, so it has NOT been run on a real
    Windows machine yet. Treat the first run on Windows as a test
    run and check the output carefully. The windowless launch
    path (wscript.exe / run-hidden.vbs, CreateNoWindow and the
    pythonw.exe selection) has likewise NOT been verified on a
    real Windows machine yet; only the parser check and the
    -DryRun plan in a shim environment on Linux were checked.

.PARAMETER ApiBase
    Base URL of the Okuninushi instance, e.g.
    https://okuninushi.example.ts.net

.PARAMETER InstallDir
    Where the runner is placed. Default:
    %ProgramData%\okuninushi\hayatama

.PARAMETER Projects
    Project keys this runner is meant to serve, e.g.
    -Projects demo,website. Required for installation: an empty
    scope stops the installer, because a runner without a scope
    can claim jobs of every project and race runners on other
    machines. The authoritative setting lives on the server
    (/admin/runners); keep both sides in sync.

.PARAMETER TokenFile
    Path of the file that holds the runner token. Default:
    <InstallDir>\token.txt. When the file exists it is kept as is;
    when it does not, the token is asked for once (hidden input)
    and written to this path. The value is never displayed.

.PARAMETER Mode
    Service, ScheduledTask or Manual. When omitted (and neither
    -RegisterTask nor -Manual is given) the script asks.

.PARAMETER DryRun
    Print the plan only; change nothing.

.PARAMETER Uninstall
    Remove the installed runner instead of installing it.

.PARAMETER DeleteTokenFile / KeepTokenFile
    Uninstall only: delete or keep the token file without asking.

.EXAMPLE
    .\install-runner.ps1 -ApiBase https://okuninushi.example.ts.net -Projects demo,website -Mode ScheduledTask

.EXAMPLE
    .\install-runner.ps1 -ApiBase https://okuninushi.example.ts.net -Projects demo -Mode Service -InstallDir F:\okuninushi\hayatama

.EXAMPLE
    .\install-runner.ps1 -Uninstall
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$ApiBase,
    [string]$InstallDir = '',
    [string]$SourceDir = $PSScriptRoot,
    [string]$RunnerName = $env:COMPUTERNAME,
    [string[]]$Projects,
    [string]$TokenFile,
    [string]$Shell = '',
    [string[]]$PassEnv = @('PYTHONUTF8', 'TMP', 'TEMP', 'PATH'),
    [string]$Mode = '',
    [switch]$RegisterTask,
    [switch]$Manual,
    [switch]$DryRun,
    [switch]$Uninstall,
    [switch]$DeleteTokenFile,
    [switch]$KeepTokenFile
)

$ErrorActionPreference = 'Stop'

$script:ServiceName = 'OkuninushiHayatamaRunner'
$script:TaskName = 'Okuninushi CIRunner'
$script:MinPythonMajor = 3
$script:MinPythonMinor = 10

function Test-DryRun {
    return ($DryRun -or $WhatIfPreference)
}

function Write-Plan([string]$Text) {
    if (Test-DryRun) {
        Write-Host "[dry-run] $Text"
    } else {
        Write-Host $Text
    }
}

function Find-CommandPath([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Find-WindowlessPython([string]$PythonExe, [string]$PythonPrefix) {
    # Only a real .exe counts as a windowless interpreter. Batch
    # shims such as pyenv's pythonw.bat still run through cmd.exe
    # and can flash a window, so they are never adopted here even
    # when they are the first 'pythonw' found on PATH. The search
    # order is: pythonw.exe (or pyw.exe for the py launcher) next
    # to the Python executable, then pythonw.exe / pyw.exe in the
    # PATH directories, then any Get-Command hit whose extension
    # is .exe. Skipped batch shims are reported so a -DryRun plan
    # shows that a .bat was seen but not chosen.
    $names = @('pythonw.exe')
    if ($PythonPrefix) { $names = @('pyw.exe', 'pythonw.exe') }
    $skipped = @()

    # 1) Next to the Python executable itself (a real install
    #    directory holds python.exe and pythonw.exe side by side;
    #    a shim directory holds only .bat files and is skipped).
    $pythonDir = $null
    if ($PythonExe) {
        try { $pythonDir = Split-Path $PythonExe } catch { $pythonDir = $null }
    }
    if ($pythonDir) {
        foreach ($name in $names) {
            $candidate = Join-Path $pythonDir $name
            if (Test-Path $candidate) { return $candidate }
        }
        foreach ($shimName in @('pythonw.bat', 'pythonw.cmd', 'pyw.bat', 'pyw.cmd')) {
            $shim = Join-Path $pythonDir $shimName
            if (Test-Path $shim) { $skipped += $shim }
        }
    }

    # 2) PATH directories, looking for the exact .exe file name
    #    so a pythonw.bat in an earlier directory cannot shadow
    #    a real pythonw.exe in a later one.
    $pathDirs = @()
    if ($env:PATH) { $pathDirs = $env:PATH -split [IO.Path]::PathSeparator }
    foreach ($dir in $pathDirs) {
        if (-not $dir) { continue }
        foreach ($name in $names) {
            $candidate = Join-Path $dir $name
            if (Test-Path $candidate) {
                if ($skipped.Count -gt 0) {
                    Write-Host "Ignoring batch shim(s) as windowless interpreter (not .exe): $($skipped -join ', ')"
                }
                return $candidate
            }
        }
        foreach ($shimName in @('pythonw.bat', 'pythonw.cmd', 'pyw.bat', 'pyw.cmd')) {
            $shim = Join-Path $dir $shimName
            if ((Test-Path $shim) -and ($skipped -notcontains $shim)) { $skipped += $shim }
        }
    }

    # 3) Get-Command fallback, filtered to .exe only. Get-Command
    #    without -All returns the first hit, which is exactly how
    #    a pyenv pythonw.bat used to be picked up, so every hit
    #    is checked by extension here.
    foreach ($baseName in @('pythonw', 'pyw')) {
        $all = @(Get-Command $baseName -All -ErrorAction SilentlyContinue)
        foreach ($hit in $all) {
            $src = $null
            try { $src = $hit.Source } catch { $src = $null }
            if (-not $src) { continue }
            if ([IO.Path]::GetExtension($src) -ieq '.exe') {
                if ($skipped.Count -gt 0) {
                    Write-Host "Ignoring batch shim(s) as windowless interpreter (not .exe): $($skipped -join ', ')"
                }
                return $src
            } elseif ($skipped -notcontains $src) {
                $skipped += $src
            }
        }
    }

    if ($skipped.Count -gt 0) {
        Write-Host "Ignoring batch shim(s) as windowless interpreter (not .exe): $($skipped -join ', ')"
    }
    return $null
}

function Get-CurrentIdentity {
    return [System.Security.Principal.WindowsIdentity]::GetCurrent()
}

function Test-IsAdmin {
    $principal = New-Object System.Security.Principal.WindowsPrincipal (Get-CurrentIdentity)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

# ------------------------------------------------------------ token ACL

function Set-TokenFileAcl([string]$Path, [bool]$IncludeSystem) {
    # Restrict the token file to the current user (read-only).
    # icacls with SIDs is used so the command does not depend on
    # localized account names. In service mode the LocalSystem
    # account additionally needs read access, because the service
    # does not run as the current user.
    if (Test-DryRun) {
        Write-Plan "icacls would restrict $Path to the current user (read-only)$(if ($IncludeSystem) { ' plus SYSTEM (read-only, needed by the service account)' })"
        return
    }
    $sid = (Get-CurrentIdentity).User.Value
    $icaclsArgs = @($Path, '/inheritance:r', '/grant:r', "*${sid}:(R)")
    if ($IncludeSystem) {
        $icaclsArgs += '/grant:r'
        $icaclsArgs += '*S-1-5-18:(R)'
    }
    & icacls.exe @icaclsArgs | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "icacls failed for $Path (exit code $LASTEXITCODE)"
    }
    Write-Host "Token file ACL set (current user, read-only$(if ($IncludeSystem) { '; plus SYSTEM read-only for the service account' })): $Path"
}

# ------------------------------------------------------------ API calls
# The token is passed in memory only and never printed.

function Get-PendingJobs([string]$Base, [string]$Token) {
    try {
        $resp = Invoke-RestMethod -Method Get -Uri "$Base/api/v1/ci/pending" `
            -Headers @{ Authorization = "Bearer $Token" } -TimeoutSec 15
        return [int]$resp.pending_jobs
    } catch {
        Write-Warning "Could not check pending jobs ($Base/api/v1/ci/pending): $($_.Exception.Message)"
        return $null
    }
}

function Show-PendingWarning([string]$Base, [string]$Token, [string]$When) {
    if (-not $Token) {
        Write-Host "Pending-jobs check skipped ($When): no token available yet."
        return
    }
    $pending = Get-PendingJobs $Base $Token
    if ($null -eq $pending) { return }
    Write-Host "Pending CI jobs on the server ($When): $pending"
    if ($pending -ne 0) {
        Write-Warning "$pending job(s) are waiting. As soon as this runner starts it may claim jobs for its configured projects (see /admin/runners). This is a warning only; nothing is blocked."
    }
}

function Read-TokenFromFile([string]$Path) {
    if (Test-Path $Path) {
        try {
            $value = (Get-Content $Path -Raw).Trim()
            if ($value) { return $value }
        } catch {
            Write-Warning "Could not read the token file $Path : $($_.Exception.Message)"
        }
    }
    return $null
}

function Test-HeartbeatOnce([string]$Base, [string]$Token) {
    # One connection test. On HTTP 200 the server has recorded the
    # heartbeat, which updates the runner's last-seen time shown on
    # /admin/runners. There is no API to read that timestamp back,
    # so success here plus the time below is the confirmation; the
    # admin page should show the same time.
    try {
        $resp = Invoke-WebRequest -Method Post -Uri "$Base/api/v1/ci/runners/heartbeat" `
            -Headers @{ Authorization = "Bearer $Token" } `
            -Body '{}' -ContentType 'application/json' -TimeoutSec 15 -UseBasicParsing
        $when = Get-Date
        Write-Host "Connection test OK: heartbeat returned HTTP $($resp.StatusCode) at $($when.ToString('yyyy-MM-dd HH:mm:ss'))."
        Write-Host "The server updates the runner's last-seen time on every heartbeat, so /admin/runners should now show about that time for '$RunnerName'."
        return $true
    } catch {
        $status = $null
        if ($_.Exception.Response) {
            try { $status = [int]$_.Exception.Response.StatusCode } catch { $status = $null }
        }
        if ($status -eq 401) {
            Write-Warning 'Connection test FAILED: the server returned HTTP 401 (invalid runner token). The runner was NOT started. Create a new runner on /admin/runners, then re-run this installer with the new token file.'
        } else {
            Write-Warning "Connection test could not be completed: $($_.Exception.Message)"
        }
        return $false
    }
}

# ------------------------------------------------------------ uninstall

function Stop-RunnerProcessTree([string]$Dir) {
    $pidFile = Join-Path $Dir 'runner.pid'
    if (-not (Test-Path $pidFile)) { return }
    $pidText = (Get-Content $pidFile -Raw).Trim()
    $runnerPid = 0
    if (-not [int]::TryParse($pidText, [ref]$runnerPid)) {
        Write-Warning "runner.pid does not contain a PID; ignoring it."
        return
    }
    $proc = Get-CimInstance Win32_Process -Filter "ProcessId = $runnerPid" -ErrorAction SilentlyContinue
    if (-not $proc) {
        Write-Plan "Recorded runner process $runnerPid is no longer running."
        return
    }
    if ($proc.CommandLine -notlike '*runner.py*') {
        Write-Warning "PID $runnerPid exists but is not the runner (command line does not mention runner.py); it was NOT stopped."
        return
    }
    if (Test-DryRun) {
        Write-Plan "Would stop the runner process tree: taskkill /PID $runnerPid /T /F"
        return
    }
    Write-Host "Stopping the runner process tree (PID $runnerPid)..."
    & taskkill.exe /PID $runnerPid /T /F | Out-Null
}

function Invoke-Uninstall {
    Write-Host "Uninstalling the Okuninushi CI runner from $InstallDir"

    # Service (if present)
    $svc = Get-Service -Name $script:ServiceName -ErrorAction SilentlyContinue
    if ($svc) {
        if (Test-DryRun) {
            Write-Plan "Would stop and delete the Windows service '$($script:ServiceName)'."
        } else {
            if (-not (Test-IsAdmin)) {
                throw 'Removing the Windows service needs administrator rights. Re-run from an elevated PowerShell.'
            }
            if ($svc.Status -ne 'Stopped') { Stop-Service -Name $script:ServiceName -Force -ErrorAction SilentlyContinue }
            & sc.exe delete $script:ServiceName | Out-Null
            Write-Host "Service '$($script:ServiceName)' removed."
        }
    }

    # Scheduled task (if present)
    $task = Get-ScheduledTask -TaskName $script:TaskName -ErrorAction SilentlyContinue
    if ($task) {
        if (Test-DryRun) {
            Write-Plan "Would stop and unregister the scheduled task '$($script:TaskName)'."
        } else {
            Stop-ScheduledTask -TaskName $script:TaskName -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $script:TaskName -Confirm:$false
            Write-Host "Scheduled task '$($script:TaskName)' removed."
        }
    }

    # A manually started runner (PID file)
    if (Test-Path $InstallDir) { Stop-RunnerProcessTree $InstallDir }

    # Token file: ask unless a switch decided already.
    $tokenPath = $TokenFile
    if (-not $tokenPath) { $tokenPath = Join-Path $InstallDir 'token.txt' }
    $deleteToken = $false
    if ($DeleteTokenFile) { $deleteToken = $true }
    elseif ($KeepTokenFile) { $deleteToken = $false }
    elseif (Test-Path $tokenPath) {
        if (Test-DryRun) {
            Write-Plan "Would ask whether to delete the token file $tokenPath (it is kept by default)."
        } else {
            $answer = Read-Host "Delete the token file $tokenPath ? [y/N] (no = keep it for a later reinstall)"
            $deleteToken = ($answer -match '^(y|yes)$')
        }
    }
    if ($deleteToken -and (Test-Path $tokenPath)) {
        if (Test-DryRun) { Write-Plan "Would delete the token file $tokenPath" }
        else { Remove-Item $tokenPath -Force; Write-Host "Token file deleted: $tokenPath" }
    } elseif (Test-Path $tokenPath) {
        Write-Host "Token file kept: $tokenPath"
    }

    # Installed files. The work directory is scratch space created
    # by the runner and is removed with the installation.
    $files = @(
        'runner.py', 'runner.json', 'runner-scope.txt', 'runner.pid',
        'start-runner.ps1', 'stop-runner.ps1', 'run-hidden.vbs',
        'uninstall-runner.ps1', 'hayatama-service.cs', 'hayatama-service.exe',
        'runner-service.log', 'runner.log'
    )
    foreach ($name in $files) {
        $path = Join-Path $InstallDir $name
        if (Test-Path $path) {
            if (Test-DryRun) { Write-Plan "Would remove $path" }
            else { Remove-Item $path -Force; Write-Host "Removed $path" }
        }
    }
    $workDir = Join-Path $InstallDir 'work'
    if (Test-Path $workDir) {
        if (Test-DryRun) { Write-Plan "Would remove the work directory $workDir" }
        else { Remove-Item $workDir -Recurse -Force; Write-Host "Removed $workDir" }
    }
    if ((Test-Path $InstallDir) -and -not (Test-DryRun)) {
        $left = Get-ChildItem $InstallDir -Force -ErrorAction SilentlyContinue
        if (-not $left) {
            Remove-Item $InstallDir -Force
            Write-Host "Removed $InstallDir"
        } else {
            Write-Host "Kept $InstallDir because it still contains other files."
        }
    }
    Write-Host 'Uninstall finished. The runner registration on the server still exists; delete it on /admin/runners if it is no longer needed.'
}

# ------------------------------------------------------------ generated files

function ConvertTo-CSharpString([string]$Value) {
    return '"' + ($Value -replace '\\', '\\' -replace '"', '\"') + '"'
}

function Write-StartScript([string]$Dir, [string]$LaunchExe, [string]$LaunchPrefix, [string]$TokenPath) {
    # start-runner.ps1: pending-jobs check, then start runner.py
    # without a window and record its PID in runner.pid. The
    # child is launched with CreateNoWindow (ProcessStartInfo),
    # not Start-Process -WindowStyle Hidden, and this script
    # itself is normally started hidden via run-hidden.vbs
    # (wscript.exe) -- the same path for ScheduledTask and for
    # manual starts.
    $content = @'
$ErrorActionPreference = 'Stop'
$installDir = '__DIR__'
$pythonExe = '__EXE__'
$pythonPrefix = '__PREFIX__'
$tokenFile = '__TOKEN__'
$apiBase = '__API__'
$pidFile = Join-Path $installDir 'runner.pid'
$runnerPy = Join-Path $installDir 'runner.py'
$config = Join-Path $installDir 'runner.json'

if (Test-Path $pidFile) {
    $oldPid = 0
    if ([int]::TryParse((Get-Content $pidFile -Raw).Trim(), [ref]$oldPid)) {
        $old = Get-CimInstance Win32_Process -Filter "ProcessId = $oldPid" -ErrorAction SilentlyContinue
        if ($old -and $old.CommandLine -like '*runner.py*') {
            Write-Host "The runner is already running (PID $oldPid). Not starting a second one."
            exit 0
        }
    }
}

$token = $null
if (Test-Path $tokenFile) { $token = (Get-Content $tokenFile -Raw).Trim() }
if ($token) {
    try {
        $pending = Invoke-RestMethod -Method Get -Uri "$apiBase/api/v1/ci/pending" -Headers @{ Authorization = "Bearer $token" } -TimeoutSec 15
        Write-Host "Pending CI jobs on the server: $($pending.pending_jobs)"
        if ($pending.pending_jobs -ne 0) {
            Write-Warning "$($pending.pending_jobs) job(s) are waiting; this runner may claim some of them as soon as it starts."
        }
    } catch {
        Write-Warning "Could not check pending jobs: $($_.Exception.Message)"
    }
    $token = $null
}

$env:PYTHONUTF8 = '1'
$argString = ''
if ($pythonPrefix) { $argString += $pythonPrefix + ' ' }
$argString += '"' + $runnerPy + '" "' + $config + '"'
# Launch with CREATE_NO_WINDOW via ProcessStartInfo. The
# hidden-window style of Start-Process is not used: it can
# still flash a window when the default terminal is Windows
# Terminal. When $pythonExe is pythonw.exe the process is
# windowless by itself; CreateNoWindow covers the python.exe
# fallback as well. This script itself is normally started
# hidden via run-hidden.vbs (wscript.exe), the same windowless
# path the scheduled task uses.
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $pythonExe
$psi.Arguments = $argString
$psi.WorkingDirectory = $installDir
$psi.UseShellExecute = $false
$psi.CreateNoWindow = $true
$proc = [System.Diagnostics.Process]::Start($psi)
Set-Content -Path $pidFile -Value $proc.Id -Encoding ascii
Write-Host "Runner started (PID $($proc.Id)). Stop it with stop-runner.ps1 in the same directory."
'@
    $content = $content.Replace('__DIR__', $Dir).Replace('__EXE__', $LaunchExe).Replace('__PREFIX__', $LaunchPrefix).Replace('__TOKEN__', $TokenPath).Replace('__API__', $ApiBase)
    $path = Join-Path $Dir 'start-runner.ps1'
    if (Test-DryRun) { Write-Plan "Would write $path (launches $LaunchExe with CreateNoWindow = true; no -WindowStyle Hidden; normally started via wscript.exe / run-hidden.vbs)" }
    else { [IO.File]::WriteAllText($path, $content, (New-Object Text.UTF8Encoding $false)); Write-Host "Wrote $path" }
}

function Write-StopScript([string]$Dir) {
    $content = @'
$ErrorActionPreference = 'Stop'
$installDir = '__DIR__'
$pidFile = Join-Path $installDir 'runner.pid'
if (-not (Test-Path $pidFile)) {
    Write-Host 'runner.pid not found: no runner started by start-runner.ps1 is recorded.'
    exit 0
}
$runnerPid = 0
if (-not [int]::TryParse((Get-Content $pidFile -Raw).Trim(), [ref]$runnerPid)) {
    Write-Warning 'runner.pid does not contain a PID; removing it.'
    Remove-Item $pidFile -Force
    exit 0
}
$proc = Get-CimInstance Win32_Process -Filter "ProcessId = $runnerPid" -ErrorAction SilentlyContinue
if (-not $proc) {
    Write-Host "The recorded runner process $runnerPid is no longer running."
    Remove-Item $pidFile -Force
    exit 0
}
if ($proc.CommandLine -notlike '*runner.py*') {
    Write-Warning "PID $runnerPid is not the runner (command line does not mention runner.py); nothing was stopped."
    exit 1
}
& taskkill.exe /PID $runnerPid /T /F | Out-Null
Remove-Item $pidFile -Force
Write-Host "Runner process tree (PID $runnerPid) stopped. No other Python processes were touched."
'@
    $content = $content.Replace('__DIR__', $Dir)
    $path = Join-Path $Dir 'stop-runner.ps1'
    if (Test-DryRun) { Write-Plan "Would write $path" }
    else { [IO.File]::WriteAllText($path, $content, (New-Object Text.UTF8Encoding $false)); Write-Host "Wrote $path" }
}

function Write-HiddenLauncher([string]$Dir) {
    # run-hidden.vbs: starts start-runner.ps1 with no window at
    # all (WScript.Shell Run with window style 0). This is the
    # single windowless launch path for both the scheduled task
    # (wscript.exe run-hidden.vbs) and manual starts
    # (double-click run-hidden.vbs). The hiding is done solely
    # by the Run window style 0 here; the command line does NOT
    # use -WindowStyle Hidden, which can still show a window
    # when the default terminal is Windows Terminal.
    $startPs1 = Join-Path $Dir 'start-runner.ps1'
    $lines = @(
        'Set sh = CreateObject("WScript.Shell")',
        ('cmd = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File ""' + $startPs1 + '"""'),
        'sh.Run cmd, 0, False'
    )
    $path = Join-Path $Dir 'run-hidden.vbs'
    if (Test-DryRun) { Write-Plan "Would write $path (windowless launcher: wscript.exe -> run-hidden.vbs -> powershell.exe -File start-runner.ps1, WScript.Shell Run window style 0; no -WindowStyle Hidden)" }
    else { [IO.File]::WriteAllText($path, ($lines -join "`r`n") + "`r`n", (New-Object Text.UTF8Encoding $false)); Write-Host "Wrote $path" }
}

function Write-UninstallShortcut([string]$Dir) {
    $self = Join-Path $SourceDir 'install-runner.ps1'
    $content = @'
$ErrorActionPreference = 'Stop'
& '__SELF__' -Uninstall -InstallDir '__DIR__'
'@
    $content = $content.Replace('__SELF__', $self).Replace('__DIR__', $Dir)
    $path = Join-Path $Dir 'uninstall-runner.ps1'
    if (Test-DryRun) { Write-Plan "Would write $path" }
    else { [IO.File]::WriteAllText($path, $content, (New-Object Text.UTF8Encoding $false)); Write-Host "Wrote $path" }
}

# ------------------------------------------------------------ service mode

function Install-RunnerService([string]$Dir, [string]$LaunchExe, [string]$LaunchPrefix) {
    # A Windows service must be a binary that talks to the Service
    # Control Manager, so a script cannot be registered directly
    # and external wrapper tools are deliberately not used. Instead
    # a tiny C# service host is generated here and compiled with
    # the .NET Framework compiler (csc.exe) included in Windows.
    # The host starts runner.py as a hidden child process, writes
    # its PID to runner.pid, appends its output to
    # runner-service.log, and kills the child process tree
    # (taskkill /T by PID) when the service stops.
    if (-not (Test-IsAdmin)) {
        throw 'Service mode needs administrator rights. Re-run from an elevated PowerShell, or choose -Mode ScheduledTask or -Mode Manual.'
    }
    $csc = $null
    foreach ($candidate in @(
        (Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'),
        (Join-Path $env:SystemRoot 'Microsoft.NET\Framework\v4.0.30319\csc.exe')
    )) {
        if (Test-Path $candidate) { $csc = $candidate; break }
    }
    if (-not $csc) {
        throw 'csc.exe (.NET Framework compiler) was not found, so the service host cannot be built on this machine. Choose -Mode ScheduledTask or -Mode Manual instead.'
    }

    $runnerPy = Join-Path $Dir 'runner.py'
    $config = Join-Path $Dir 'runner.json'
    $pidPath = Join-Path $Dir 'runner.pid'
    $logPath = Join-Path $Dir 'runner-service.log'
    $srcPath = Join-Path $Dir 'hayatama-service.cs'
    $exePath = Join-Path $Dir 'hayatama-service.exe'

    $cs = @'
using System;
using System.Diagnostics;
using System.IO;
using System.ServiceProcess;

public class HayatamaRunnerService : ServiceBase
{
    private Process child;
    private readonly object logLock = new object();
    private static readonly string PythonExe = __PYTHON__;
    private static readonly string PythonPrefix = __PREFIX__;
    private static readonly string InstallDir = __DIR__;
    private static readonly string RunnerPy = __RUNNER__;
    private static readonly string ConfigPath = __CONFIG__;
    private static readonly string PidPath = __PIDFILE__;
    private static readonly string LogPath = __LOGFILE__;

    public HayatamaRunnerService()
    {
        ServiceName = "OkuninushiHayatamaRunner";
        CanStop = true;
    }

    private void Log(string text)
    {
        try
        {
            lock (logLock)
            {
                File.AppendAllText(LogPath, text);
            }
        }
        catch { }
    }

    protected override void OnStart(string[] args)
    {
        var psi = new ProcessStartInfo();
        psi.FileName = PythonExe;
        string prefix = PythonPrefix.Length > 0 ? PythonPrefix + " " : "";
        psi.Arguments = prefix + "\"" + RunnerPy + "\" \"" + ConfigPath + "\"";
        psi.WorkingDirectory = InstallDir;
        psi.UseShellExecute = false;
        psi.CreateNoWindow = true;
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.EnvironmentVariables["PYTHONUTF8"] = "1";
        child = new Process();
        child.StartInfo = psi;
        child.OutputDataReceived += (s, e) => { if (e.Data != null) Log(e.Data + Environment.NewLine); };
        child.ErrorDataReceived += (s, e) => { if (e.Data != null) Log(e.Data + Environment.NewLine); };
        child.Start();
        child.BeginOutputReadLine();
        child.BeginErrorReadLine();
        File.WriteAllText(PidPath, child.Id.ToString());
    }

    protected override void OnStop()
    {
        try
        {
            if (child != null && !child.HasExited)
            {
                var kill = Process.Start(new ProcessStartInfo("taskkill.exe", "/PID " + child.Id + " /T /F")
                {
                    UseShellExecute = false,
                    CreateNoWindow = true
                });
                if (kill != null) kill.WaitForExit(15000);
            }
        }
        catch { }
        try { if (File.Exists(PidPath)) File.Delete(PidPath); } catch { }
    }

    public static void Main()
    {
        ServiceBase.Run(new HayatamaRunnerService());
    }
}
'@
    $cs = $cs.Replace('__PYTHON__', (ConvertTo-CSharpString $LaunchExe))
    $cs = $cs.Replace('__PREFIX__', (ConvertTo-CSharpString $LaunchPrefix))
    $cs = $cs.Replace('__DIR__', (ConvertTo-CSharpString $Dir))
    $cs = $cs.Replace('__RUNNER__', (ConvertTo-CSharpString $runnerPy))
    $cs = $cs.Replace('__CONFIG__', (ConvertTo-CSharpString $config))
    $cs = $cs.Replace('__PIDFILE__', (ConvertTo-CSharpString $pidPath))
    $cs = $cs.Replace('__LOGFILE__', (ConvertTo-CSharpString $logPath))

    if (Test-DryRun) {
        Write-Plan "Would write the service host source $srcPath and compile it with $csc to $exePath"
        Write-Plan "Would (re)create the Windows service '$($script:ServiceName)' (LocalSystem, automatic start) and start it"
        return
    }

    [IO.File]::WriteAllText($srcPath, $cs, (New-Object Text.UTF8Encoding $false))
    $ref = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\System.ServiceProcess.dll'
    if (-not (Test-Path $ref)) {
        $ref = Join-Path $env:SystemRoot 'Microsoft.NET\Framework\v4.0.30319\System.ServiceProcess.dll'
    }
    & $csc /nologo /target:exe "/out:$exePath" "/reference:$ref" $srcPath | Out-Null
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path $exePath)) {
        throw "Compiling the service host failed (csc exit code $LASTEXITCODE). Choose -Mode ScheduledTask or -Mode Manual instead."
    }
    Write-Host "Service host compiled: $exePath"

    $existing = Get-Service -Name $script:ServiceName -ErrorAction SilentlyContinue
    if ($existing) {
        if ($existing.Status -ne 'Stopped') { Stop-Service -Name $script:ServiceName -Force -ErrorAction SilentlyContinue }
        & sc.exe delete $script:ServiceName | Out-Null
        for ($i = 0; $i -lt 20; $i++) {
            if (-not (Get-Service -Name $script:ServiceName -ErrorAction SilentlyContinue)) { break }
            Start-Sleep -Milliseconds 500
        }
    }
    New-Service -Name $script:ServiceName -BinaryPathName ('"' + $exePath + '"') `
        -DisplayName 'Okuninushi CI runner (hayatama)' `
        -Description 'Polls the Okuninushi instance for CI jobs and runs them on this machine.' `
        -StartupType Automatic | Out-Null
    Write-Host "Service '$($script:ServiceName)' registered (LocalSystem, automatic)."
    Start-Service -Name $script:ServiceName
    Write-Host "Service '$($script:ServiceName)' started."
}

function Install-RunnerTask([string]$Dir) {
    $vbs = Join-Path $Dir 'run-hidden.vbs'
    if (Test-DryRun) {
        Write-Plan "Would (re)register the scheduled task '$($script:TaskName)' (at logon, hidden, via wscript.exe `"$vbs`") and start it"
        return
    }
    $action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument ('"' + $vbs + '"') -WorkingDirectory $Dir
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User (Get-CurrentIdentity).Name
    $principal = New-ScheduledTaskPrincipal -UserId (Get-CurrentIdentity).Name -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -Hidden -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
        -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -MultipleInstances IgnoreNew
    Register-ScheduledTask -TaskName $script:TaskName -Action $action -Trigger $trigger `
        -Principal $principal -Settings $settings `
        -Description 'Okuninushi CI runner (hayatama)' -Force | Out-Null
    Write-Host "Scheduled task '$($script:TaskName)' registered (starts at logon, no window)."
    Start-ScheduledTask -TaskName $script:TaskName
    Write-Host "Scheduled task '$($script:TaskName)' started."
}

# ================================================================ main

# Default install location: %ProgramData%\okuninushi\hayatama.
# Resolved here instead of in the parameter default so that a
# missing ProgramData variable cannot break parameter binding.
if (-not $InstallDir) {
    $programDataBase = $env:ProgramData
    if (-not $programDataBase) { $programDataBase = 'C:\ProgramData' }
    $InstallDir = Join-Path $programDataBase 'okuninushi\hayatama'
}

if ($Uninstall) {
    Invoke-Uninstall
    return
}

# Compat: the old switches map onto the mode parameter.
if (-not $Mode) {
    if ($RegisterTask) { $Mode = 'ScheduledTask' }
    elseif ($Manual) { $Mode = 'Manual' }
}

# ---------------------------------------------------------- project scope (required)

$projectList = @()
if ($Projects) {
    foreach ($entry in $Projects) {
        foreach ($part in ($entry -split ',')) {
            $key = $part.Trim()
            if ($key) { $projectList += $key }
        }
    }
}
if ($projectList.Count -eq 0) {
    Write-Warning 'No project scope given (-Projects). A runner without a scope can claim jobs from ALL projects and can race runners on other machines, so the installer stops here.'
    Write-Host 'Re-run with the project keys this machine should serve, for example:'
    Write-Host '    .\install-runner.ps1 -ApiBase https://<host> -Projects demo,website -Mode ScheduledTask'
    Write-Host 'Note: the scope is enforced on the server side. Set the same list on /admin/runners for this runner (when registering it, or by editing the existing registration). This installer cannot change the server-side registration; it only records the list in runner-scope.txt.'
    throw 'Project scope is required (-Projects). Nothing was changed.'
}
Write-Host "Project scope: $($projectList -join ', ')"
Write-Host 'Reminder: the authoritative scope is the server-side setting on /admin/runners. Make sure it matches this list; this installer records the list in runner-scope.txt for reference.'

# ---------------------------------------------------------- mode selection

if (-not $Mode) {
    if (Test-DryRun) {
        $Mode = 'Manual'
        Write-Plan 'No -Mode given; showing the plan for Manual mode. Pass -Mode Service or -Mode ScheduledTask to plan those instead.'
    } else {
        Write-Host 'How should the runner stay resident?'
        Write-Host '  1 = Service (Windows service; needs administrator rights and csc.exe)'
        Write-Host '  2 = ScheduledTask (starts at logon, no window)'
        Write-Host '  3 = Manual (not resident; start it with start-runner.ps1 when needed)'
        $choice = Read-Host 'Choose 1, 2 or 3'
        switch ($choice) {
            '1' { $Mode = 'Service' }
            '2' { $Mode = 'ScheduledTask' }
            '3' { $Mode = 'Manual' }
            default { throw "Unknown choice '$choice'. Nothing was changed." }
        }
    }
}
if ($Mode -notin @('Service', 'ScheduledTask', 'Manual')) {
    throw "Unknown -Mode '$Mode' (use Service, ScheduledTask or Manual). Nothing was changed."
}
Write-Host "Resident mode: $Mode"

# Service mode fails late (after files are placed) when the
# machine cannot host a service, so check its prerequisites now,
# before anything is changed.
if ($Mode -eq 'Service' -and -not (Test-DryRun)) {
    if (-not (Test-IsAdmin)) {
        throw 'Service mode needs administrator rights. Re-run from an elevated PowerShell, or choose -Mode ScheduledTask or -Mode Manual. Nothing was changed.'
    }
    $cscFound = $false
    foreach ($candidate in @(
        (Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'),
        (Join-Path $env:SystemRoot 'Microsoft.NET\Framework\v4.0.30319\csc.exe')
    )) {
        if (Test-Path $candidate) { $cscFound = $true; break }
    }
    if (-not $cscFound) {
        throw 'csc.exe (.NET Framework compiler) was not found, so the service host cannot be built on this machine. Choose -Mode ScheduledTask or -Mode Manual instead. Nothing was changed.'
    }
}

# ---------------------------------------------------------- environment checks

$pythonExe = Find-CommandPath 'python'
$pythonPrefix = ''
if (-not $pythonExe) {
    $pyLauncher = Find-CommandPath 'py'
    if ($pyLauncher) {
        $pythonExe = $pyLauncher
        $pythonPrefix = '-3'
    }
}
if (-not $pythonExe) {
    Write-Host 'Python was not found on PATH.'
    Write-Host "runner.py needs Python $($script:MinPythonMajor).$($script:MinPythonMinor) or later (standard library only). Python is not bundled with this installer."
    Write-Host 'Install it in one of these ways, then re-run this script:'
    Write-Host '  * https://www.python.org/downloads/  (tick "Add python.exe to PATH")'
    Write-Host '  * or: winget install Python.Python.3.12'
    Write-Host 'If typing "python" opens the Microsoft Store, turn off the python app execution aliases under Windows Settings > Apps > Advanced app settings > App execution aliases.'
    throw 'Python is required. Nothing was changed.'
}
$versionArgs = @()
if ($pythonPrefix) { $versionArgs += $pythonPrefix }
$versionArgs += '--version'
$versionText = (& $pythonExe @versionArgs 2>&1 | Out-String).Trim()
$versionMatch = [regex]::Match($versionText, 'Python\s+(\d+)\.(\d+)')
if (-not $versionMatch.Success) {
    throw "Could not read the Python version ('$versionText'). If this is the Microsoft Store stub, install Python from https://www.python.org and re-run."
}
$pyMajor = [int]$versionMatch.Groups[1].Value
$pyMinor = [int]$versionMatch.Groups[2].Value
if ($pyMajor -lt $script:MinPythonMajor -or ($pyMajor -eq $script:MinPythonMajor -and $pyMinor -lt $script:MinPythonMinor)) {
    Write-Host "Found $versionText, but runner.py needs Python $($script:MinPythonMajor).$($script:MinPythonMinor) or later."
    Write-Host 'Install a newer Python from https://www.python.org/downloads/ (or: winget install Python.Python.3.12), then re-run this script.'
    throw 'Python is too old. Nothing was changed.'
}
Write-Host "Python: $versionText ($pythonExe)"

# The windowless interpreter, when available. Only a real
# pythonw.exe / pyw.exe (.exe) is adopted; batch shims such as
# pyenv's pythonw.bat are ignored (see Find-WindowlessPython).
$launchExe = $pythonExe
$launchPrefix = $pythonPrefix
$pythonw = Find-WindowlessPython $pythonExe $pythonPrefix
if ($pythonw) {
    $launchExe = $pythonw
    # pythonw.exe is invoked directly and needs no launcher
    # prefix; pyw.exe is the py launcher itself and keeps it.
    if ((Split-Path $pythonw -Leaf) -notlike 'pyw*') { $launchPrefix = '' }
    Write-Host "Windowless interpreter: $pythonw"
    if (Test-DryRun) { Write-Plan "Windowless interpreter: $pythonw (.exe only; batch shims such as pythonw.bat are not used)" }
} else {
    Write-Host 'pythonw.exe was not found (batch shims such as pythonw.bat are not used as a windowless interpreter); the runner will be started via CreateNoWindow so no window appears.'
    if (Test-DryRun) { Write-Plan 'Windowless interpreter: none (.exe not found; batch shims ignored) -- start-runner.ps1 / the service host will use CreateNoWindow = true instead' }
}

$gitExe = Find-CommandPath 'git'
if (-not $gitExe) {
    Write-Host 'git was not found on PATH. Install Git for Windows (https://git-scm.com) and re-run.'
    throw 'git is required. Nothing was changed.'
}
Write-Host "git: $(& $gitExe --version)"

$runnerPySource = Join-Path $SourceDir 'runner.py'
if (-not (Test-Path $runnerPySource)) {
    throw "runner.py not found in $SourceDir. Run this script from the hayatama directory or pass -SourceDir."
}

if (-not $ApiBase) {
    if (Test-DryRun) { throw '-ApiBase is required (also for -DryRun, so the plan can show the target).' }
    $ApiBase = Read-Host 'Okuninushi base URL (e.g. https://okuninushi.example.ts.net)'
}
$ApiBase = $ApiBase.Trim().TrimEnd('/')
if ($ApiBase -notmatch '^https?://') {
    throw "-ApiBase must start with http:// or https:// (got '$ApiBase')."
}
Write-Host "Instance: $ApiBase"
Write-Host "Install directory: $InstallDir"

# Shell for CI jobs: pwsh when present, else Windows PowerShell.
$shellName = $Shell
if (-not $shellName) {
    if (Find-CommandPath 'pwsh') { $shellName = 'pwsh' }
    elseif (Find-CommandPath 'powershell') { $shellName = 'powershell' }
    else { throw 'Neither pwsh nor powershell was found on PATH.' }
} elseif (-not (Find-CommandPath $shellName)) {
    throw "Shell '$shellName' was not found on PATH."
}
Write-Host "Job shell: $shellName"

if (-not $TokenFile) { $TokenFile = Join-Path $InstallDir 'token.txt' }
Write-Host "Token file: $TokenFile"

# ---------------------------------------------------------- pending check before install
# Only possible when a token file from an earlier install exists;
# the first install checks again after the token is in place.

$preToken = Read-TokenFromFile $TokenFile
if ($preToken) {
    Show-PendingWarning $ApiBase $preToken 'before install'
    $preToken = $null
} else {
    Write-Host 'Pending-jobs check before install skipped: no token file yet (it is checked again before the runner starts).'
}

# ---------------------------------------------------------- placement

$workDir = Join-Path $InstallDir 'work'
if (Test-DryRun) {
    Write-Plan "Would create $InstallDir and $workDir"
    Write-Plan "Would copy $runnerPySource to $(Join-Path $InstallDir 'runner.py')"
} else {
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    New-Item -ItemType Directory -Force -Path $workDir | Out-Null
    Copy-Item $runnerPySource (Join-Path $InstallDir 'runner.py') -Force
    Write-Host "Placed runner.py in $InstallDir"
}

# Token: keep an existing file; otherwise ask once (hidden input)
# and write it. The value never reaches the screen or a log.
$includeSystem = ($Mode -eq 'Service')
if (Test-Path $TokenFile) {
    Write-Host "Token file already exists and is kept: $TokenFile"
    Set-TokenFileAcl $TokenFile $includeSystem
} else {
    if (Test-DryRun) {
        Write-Plan "Would ask for the runner token once (hidden input) and write it to $TokenFile"
        Write-Plan "Would restrict $TokenFile with icacls to the current user (read-only)$(if ($includeSystem) { ' plus SYSTEM (read-only) for the service account' })"
    } else {
        $tokenParent = Split-Path $TokenFile
        if ($tokenParent -and -not (Test-Path $tokenParent)) {
            New-Item -ItemType Directory -Force -Path $tokenParent | Out-Null
        }
        $secure = Read-Host 'Runner token (shown once on /admin/runners when the runner was created)' -AsSecureString
        $plain = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
            [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure))
        try {
            [IO.File]::WriteAllText($TokenFile, $plain, (New-Object Text.ASCIIEncoding))
        } finally {
            $plain = $null
            $secure = $null
        }
        Write-Host "Token written to $TokenFile (value not shown)"
        Set-TokenFileAcl $TokenFile $includeSystem
    }
}

# runner.json: keys match runner.py exactly (api_base, name,
# token_file, token, shell, prelude, pass_env, work_dir,
# poll_interval_secs, concurrency, local_repos_dir,
# keep_failed_workdir). The token itself is never in this file.
$prelude = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; `$OutputEncoding = [System.Text.Encoding]::UTF8; `$ErrorActionPreference = 'Stop'; `$env:PYTHONUTF8 = '1'"
$config = [ordered]@{
    api_base            = $ApiBase
    name                = $RunnerName
    token_file          = $TokenFile
    token               = $null
    shell               = @($shellName, '-NoProfile', '-Command')
    prelude             = $prelude
    pass_env            = @($PassEnv)
    work_dir            = $workDir
    poll_interval_secs  = 5
    concurrency         = 1
    local_repos_dir     = $null
    keep_failed_workdir = $false
}
$configPath = Join-Path $InstallDir 'runner.json'
$configJson = $config | ConvertTo-Json -Depth 4
if (Test-DryRun) {
    Write-Plan "Would write $configPath :"
    Write-Host $configJson
} else {
    # UTF-8 without BOM: Python's json.load cannot read a BOM.
    [IO.File]::WriteAllText($configPath, $configJson, (New-Object Text.UTF8Encoding $false))
    Write-Host "Wrote $configPath"
}

$scopePath = Join-Path $InstallDir 'runner-scope.txt'
if (Test-DryRun) {
    Write-Plan "Would write the project scope reference to $scopePath"
} else {
    [IO.File]::WriteAllText($scopePath, ($projectList -join "`r`n") + "`r`n", (New-Object Text.UTF8Encoding $false))
    Write-Host "Wrote $scopePath (reference only; the binding setting is on /admin/runners)"
}

Write-StartScript $InstallDir $launchExe $launchPrefix $TokenFile
Write-StopScript $InstallDir
Write-HiddenLauncher $InstallDir
Write-UninstallShortcut $InstallDir

if (Test-DryRun) {
    Write-Host ''
    Write-Host 'Dry run finished: nothing was changed.'
    Write-Host "Planned resident mode: $Mode"
    if ($Mode -eq 'Service') {
        Write-Plan "Would build and register the Windows service '$($script:ServiceName)' (see Install-RunnerService for the constraints)"
        Write-Plan "Windowless launch path: service host -> $launchExe with CreateNoWindow = true (unchanged); -WindowStyle Hidden is not used"
    } elseif ($Mode -eq 'ScheduledTask') {
        Write-Plan "Would register and start the scheduled task '$($script:TaskName)'"
        Write-Plan "Windowless launch path: wscript.exe -> $(Join-Path $InstallDir 'run-hidden.vbs') -> start-runner.ps1 -> $launchExe with CreateNoWindow = true; -WindowStyle Hidden is not used"
    } else {
        Write-Plan 'Would leave start-runner.ps1 / stop-runner.ps1 / run-hidden.vbs for manual use'
        Write-Plan "Windowless launch path: wscript.exe -> $(Join-Path $InstallDir 'run-hidden.vbs') -> start-runner.ps1 -> $launchExe with CreateNoWindow = true (same path as ScheduledTask); -WindowStyle Hidden is not used"
    }
    Write-Plan 'Would then run one heartbeat connection test (skipped in dry-run because it updates the server-side last-seen time)'
    return
}

# ---------------------------------------------------------- pending check before start

$checkToken = Read-TokenFromFile $TokenFile
Show-PendingWarning $ApiBase $checkToken 'before start'

# ---------------------------------------------------------- connection test

$verified = $false
if ($checkToken) {
    $verified = Test-HeartbeatOnce $ApiBase $checkToken
    $checkToken = $null
} else {
    Write-Warning 'No token available; the connection test was skipped.'
}

if (-not $verified) {
    Write-Warning 'The runner was installed but NOT started, because the connection test did not succeed. Fix the cause above, then start it via run-hidden.vbs (wscript.exe, no window) or start-runner.ps1 in a shell to see errors (or re-run this installer).'
    Write-Host "Installed in: $InstallDir"
    return
}

# ---------------------------------------------------------- start

switch ($Mode) {
    'Service' {
        Install-RunnerService $InstallDir $launchExe $launchPrefix
        Write-Host 'Stop it with: Stop-Service -Name OkuninushiHayatamaRunner'
        Write-Host 'Remove it with: .\install-runner.ps1 -Uninstall (administrator rights required)'
    }
    'ScheduledTask' {
        Install-RunnerTask $InstallDir
        Start-Sleep -Seconds 2
        if (Test-Path (Join-Path $InstallDir 'runner.pid')) {
            Write-Host "Runner process recorded in runner.pid: $((Get-Content (Join-Path $InstallDir 'runner.pid') -Raw).Trim())"
        } else {
            Write-Warning 'The task started but runner.pid did not appear yet. Check again in a few seconds; if it never appears, run start-runner.ps1 manually once to see the error.'
        }
        Write-Host 'Stop it with: Stop-ScheduledTask -TaskName ''Okuninushi CIRunner'' and then stop-runner.ps1'
    }
    'Manual' {
        Write-Host 'The runner is not resident. To run CI on this machine:'
        Write-Host "    Start (no window, same path as ScheduledTask): wscript.exe `"$(Join-Path $InstallDir 'run-hidden.vbs')`"  (or double-click run-hidden.vbs)"
        Write-Host "    Start (in a shell, to see errors): & '$(Join-Path $InstallDir 'start-runner.ps1')'  (the runner child still starts with CreateNoWindow / the windowless interpreter)"
        Write-Host "    Stop (only its own process tree): & '$(Join-Path $InstallDir 'stop-runner.ps1')'"
    }
}

Write-Host ''
Write-Host "Done. Runner '$RunnerName' installed in $InstallDir (mode: $Mode)."
Write-Host "Confirm on $ApiBase/admin/runners that the runner's last-seen time was updated."
