<#
.SYNOPSIS
    Okuninushi CI runner installer for Windows.

.DESCRIPTION
    Places runner.py and its configuration on a Windows machine:

      * checks that Python 3 and git are available,
      * asks for the runner's project scope — an empty scope
        means this runner may claim jobs from ALL projects and can
        race runners on other machines, so an empty answer warns,
      * stores the runner token in a token_file readable only by the
        current user instead of inside runner.json,
      * configures the pwsh shell with the UTF-8 prelude,
        $ErrorActionPreference='Stop' and pass_env names,
      * checks pending jobs (GET /api/v1/ci/pending) before the
        first start,
      * optionally registers a logon scheduled task (hidden window),
        or prints the manual start command.

    Run it from the directory that contains runner.py (this script
    lives next to it), or pass -SourceDir.

.EXAMPLE
    .\install-runner.ps1 -ApiBase https://okuninushi.example.ts.net -Projects demo,website -RegisterTask

    .\install-runner.ps1            # interactive; manual start
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$ApiBase,
    [string]$InstallDir = (Join-Path $HOME 'hayatama'),
    [string]$SourceDir = $PSScriptRoot,
    [string]$RunnerName = $env:COMPUTERNAME,
    [string[]]$Projects,
    [string]$TokenFile,
    [string]$Shell = 'pwsh',
    [string[]]$PassEnv = @('PYTHONUTF8'),
    [switch]$RegisterTask,
    [switch]$Manual
)

$ErrorActionPreference = 'Stop'

function Find-Command([string]$Name, [string[]]$Fallbacks = @()) {
    foreach ($candidate in @($Name) + $Fallbacks) {
        $cmd = Get-Command $candidate -ErrorAction SilentlyContinue
        if ($cmd) { return $cmd.Source }
    }
    return $null
}

# ---------------------------------------------------------------- checks

$python = Find-Command 'python' @('py', 'python3')
if (-not $python) {
    throw 'Python 3 was not found on PATH. Install Python 3 (https://www.python.org) and re-run.'
}
$pythonVersion = & $python --version 2>&1
Write-Host "Python: $pythonVersion ($python)"

$git = Find-Command 'git'
if (-not $git) {
    throw 'git was not found on PATH. Install Git for Windows (https://git-scm.com) and re-run.'
}
Write-Host "git: $(& $git --version)"

$runnerPy = Join-Path $SourceDir 'runner.py'
if (-not (Test-Path $runnerPy)) {
    throw "runner.py not found in $SourceDir. Run this script from the hayatama directory or pass -SourceDir."
}

if (-not $ApiBase) {
    $ApiBase = Read-Host 'Okuninushi base URL (e.g. https://okuninushi.example.ts.net)'
}
$ApiBase = $ApiBase.TrimEnd('/')

# ------------------------------------------------------- project scope

if ($null -eq $Projects) {
    $answer = Read-Host 'Project keys this runner may claim jobs from, comma-separated (empty = ALL projects)'
    if ($answer) {
        $Projects = $answer -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ }
    } else {
        $Projects = @()
    }
}
if (-not $Projects -or $Projects.Count -eq 0) {
    Write-Warning 'Project scope is EMPTY: this runner may claim jobs from ALL projects and can race runners on other machines (#15). Restrict it later on /admin/runners if that is not intended.'
} else {
    Write-Host "Project scope: $($Projects -join ', ')"
    Write-Host 'Note: the scope itself is enforced server-side. Set it on /admin/runners (or with create-runner on the server) to match this list; this script records it in runner-scope.txt for reference.'
}

# ---------------------------------------------------------------- token

if (-not $TokenFile) {
    $TokenFile = Join-Path $InstallDir 'token.txt'
}
$token = $null
if (Test-Path $TokenFile) {
    Write-Host "Token file already exists: $TokenFile (kept)"
} else {
    $secure = Read-Host 'Runner token (shown once on /admin/runners when the runner was created)' -AsSecureString
    $token = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
        [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure))
}

# ------------------------------------------------------------- placement

if ($PSCmdlet.ShouldProcess($InstallDir, 'install the CI runner')) {
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $workDir = Join-Path $InstallDir 'work'
    New-Item -ItemType Directory -Force -Path $workDir | Out-Null

    Copy-Item $runnerPy (Join-Path $InstallDir 'runner.py') -Force

    if ($token) {
        Set-Content -Path $TokenFile -Value $token -Encoding ascii -NoNewline
        # Restrict the token file to the current user only.
        $acl = Get-Acl $TokenFile
        $acl.SetAccessRuleProtection($true, $false)
        $rule = New-Object System.Security.AccessControl.FileSystemAccessRule(
            [System.Security.Principal.WindowsIdentity]::GetCurrent().Name,
            'FullControl', 'Allow')
        $acl.AddAccessRule($rule)
        Set-Acl -Path $TokenFile -AclObject $acl
        $token = $null
    }

    $shellArgv = @($Shell, '-NoProfile', '-Command')
    $prelude = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; " +
               "`$OutputEncoding = [System.Text.Encoding]::UTF8; " +
               "`$ErrorActionPreference = 'Stop'; " +
               "`$env:PYTHONUTF8 = '1'"
    $config = [ordered]@{
        api_base           = $ApiBase
        name               = $RunnerName
        token_file         = $TokenFile
        token              = $null
        shell              = $shellArgv
        prelude            = $prelude
        pass_env           = $PassEnv
        work_dir           = $workDir
        poll_interval_secs = 5
        concurrency        = 1
        local_repos_dir    = $null
        keep_failed_workdir = $false
    }
    $configPath = Join-Path $InstallDir 'runner.json'
    $config | ConvertTo-Json -Depth 4 | Set-Content -Path $configPath -Encoding utf8
    Write-Host "Wrote $configPath"

    if ($Projects -and $Projects.Count -gt 0) {
        Set-Content -Path (Join-Path $InstallDir 'runner-scope.txt') -Value ($Projects -join "`n") -Encoding utf8
    }
}

# ------------------------------------------------- pending jobs check

$tokenForCheck = $null
if (Test-Path $TokenFile) {
    $tokenForCheck = (Get-Content $TokenFile -Raw).Trim()
}
if ($tokenForCheck) {
    try {
        $pending = Invoke-RestMethod -Method Get -Uri "$ApiBase/api/v1/ci/pending" `
            -Headers @{ Authorization = "Bearer $tokenForCheck" } -TimeoutSec 15
        Write-Host "Pending CI jobs on the server: $($pending.pending_jobs) (#30)"
        if ($pending.pending_jobs -eq 0) {
            Write-Host 'No jobs are waiting right now; the runner will pick up new jobs as they are created.'
        }
    } catch {
        Write-Warning "Could not check pending jobs ($ApiBase/api/v1/ci/pending): $($_.Exception.Message)"
    }
    $tokenForCheck = $null
} else {
    Write-Warning 'No token available; skipping the pending-jobs check (#30).'
}

# ---------------------------------------------------------------- start

$startCommand = "& `"$python`" `"$InstallDir\runner.py`" `"$InstallDir\runner.json`""
if (-not $RegisterTask -and -not $Manual) {
    $choice = Read-Host 'Register a logon scheduled task (hidden window)? [y/N] (no = manual start)'
    $RegisterTask = ($choice -match '^(y|yes)$')
}
if ($RegisterTask) {
    if ($PSCmdlet.ShouldProcess('Okuninushi CIRunner', 'register scheduled task')) {
        $action = New-ScheduledTaskAction -Execute $python `
            -Argument "`"$InstallDir\runner.py`" `"$InstallDir\runner.json`"" `
            -WorkingDirectory $InstallDir
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
        $settings = New-ScheduledTaskSettingsSet -Hidden -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
        Register-ScheduledTask -TaskName 'Okuninushi CIRunner' -Action $action -Trigger $trigger `
            -Settings $settings -Description 'Okuninushi CI runner (hayatama)' -Force | Out-Null
        Write-Host "Scheduled task 'Okuninushi CIRunner' registered (starts at logon, hidden)."
        Write-Host 'Start it now with: Start-ScheduledTask -TaskName ''Okuninushi CIRunner'''
    }
} else {
    Write-Host 'Manual start (run in a PowerShell window):'
    Write-Host "    $startCommand"
}
