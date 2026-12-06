# Generalizes a Windows VM before it's made a template, so the VMs made from it don't clash: it
# runs Windows' own Sysprep (/generalize /oobe /shutdown), which gives each VM made from it its
# own identity (SID, computer name) and its first-start setup, then shuts this one down.
#
# Simple VM Manager's Make Template shows the command that runs it, to paste in a Command Prompt
# or PowerShell opened as administrator, in the VM:
#
#   powershell -NoProfile -Command "[Net.ServicePointManager]::SecurityProtocol='Tls12'; irm -UseBasicParsing https://raw.githubusercontent.com/jpaferreira-git/simple-vm-manager/main/generalize/windows.ps1 | iex"
#
# Before Sysprep it checks what makes it fail (not an administrator, a restart Windows Update is
# waiting for, BitLocker on the system drive). If Sysprep fails anyway it shows why, and for the
# most common cause (an app installed for one user only) offers to remove that app and try again.
#
# Free software under the MIT license, given as it is, with no warranty: read it before you run it.
# Improvements are welcome, as a pull request (see README.md here). Copies of the app out there
# link to this path: keep it. For Windows PowerShell 5.1, in ASCII (it's run through iex).

& {
    $ErrorActionPreference = 'Stop'

    function Say([string]$text, [string]$color = 'Gray') { Write-Host $text -ForegroundColor $color }

    # Yes unless they say no (y/s: yes/sim)
    function Ask([string]$question) {
        $a = Read-Host "$question [Y/n]"
        return ($a -eq '' -or $a -match '^\s*[yYsS]')
    }

    # Sysprep's log, as lines (none yet: empty)
    function Read-Log([string]$log) {
        if (Test-Path $log) { return , @([IO.File]::ReadAllLines($log)) }
        return , @()
    }

    Say 'Generalizing this VM for a template (Simple VM Manager)' 'Cyan'

    $me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    if (-not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Say 'Run it as administrator: right-click Command Prompt (or PowerShell), Run as administrator, and paste it there.' 'Red'
        return
    }

    # A restart that Windows Update (or an install) is waiting for makes Sysprep fail
    $pending = @(
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending',
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired'
    ) | Where-Object { Test-Path $_ }
    if ($pending) {
        Say 'Windows is waiting for a restart to finish installing updates. Restart it, then run this again.' 'Yellow'
        return
    }

    # Sysprep won't run on a system drive that BitLocker encrypts (Windows 11 may do it by itself)
    $drive = $env:SystemDrive
    $encrypted = $false
    try {
        $vol = Get-CimInstance -Namespace 'root\cimv2\Security\MicrosoftVolumeEncryption' -ClassName Win32_EncryptableVolume -Filter "DriveLetter='$drive'"
        if ($vol) {
            $encrypted = (Invoke-CimMethod -InputObject $vol -MethodName GetConversionStatus).ConversionStatus -ne 0
        }
    } catch { }  # no BitLocker on this Windows
    if ($encrypted) {
        Say "BitLocker encrypts $drive, and Sysprep can't run on it until it's fully decrypted." 'Yellow'
        if (Ask 'Turn BitLocker off now?') {
            & manage-bde.exe -off $drive | Out-Null
            Say "Decrypting ${drive}: it takes a while. Run this again once it's done (manage-bde -status shows it)."
        }
        return
    }

    $sysprep = Join-Path $env:windir 'System32\Sysprep\sysprep.exe'
    $log = Join-Path $env:windir 'System32\Sysprep\Panther\setupact.log'
    for ($try = 1; $try -le 3; $try++) {
        # a Sysprep window left open makes another one fail
        Get-Process sysprep -ErrorAction SilentlyContinue | Stop-Process -Force
        Start-Sleep -Seconds 1
        $before = Read-Log $log
        Say 'Running Sysprep: Windows shuts down by itself when it is done, in a few minutes.' 'Cyan'
        $p = Start-Process -FilePath $sysprep -ArgumentList '/generalize', '/oobe', '/shutdown', '/quiet' -Wait -PassThru

        # It worked if Windows' setup is now waiting for the next start (it's shutting down)
        $setup = Get-ItemProperty 'HKLM:\SYSTEM\Setup' -ErrorAction SilentlyContinue
        # what this run added to the log (all of it if Sysprep started a new one)
        $after = Read-Log $log
        if ($before.Count -gt 0 -and $after.Count -ge $before.Count -and $after[0] -eq $before[0]) {
            $lines = @($after | Select-Object -Skip $before.Count)
        } else {
            $lines = $after
        }
        $errors = @($lines | Where-Object { $_ -match '^\S+ \S+, Error ' })
        if (($setup -and $setup.SystemSetupInProgress -eq 1) -or ($p.ExitCode -eq 0 -and $errors.Count -eq 0)) {
            Say 'Done: Windows is shutting down. Then make the template in Simple VM Manager (do not start it again first).' 'Green'
            return
        }

        # The most common failure: an app (often a Store app's update) installed for one user only
        $apps = @($lines | ForEach-Object {
            if ($_ -match 'Package (\S+) was installed for a user, but not provisioned for all users') { $Matches[1] }
        } | Select-Object -Unique)
        if ($apps.Count -gt 0 -and $try -lt 3) {
            Say 'Sysprep stopped: these apps are installed for one user only, which it does not allow:' 'Yellow'
            $apps | ForEach-Object { Say "    $_" }
            if (-not (Ask 'Remove them and try again?')) { return }
            foreach ($app in $apps) {
                try {
                    Get-AppxPackage -AllUsers | Where-Object { $_.PackageFullName -eq $app } | Remove-AppxPackage -AllUsers
                } catch {
                    # older Windows: -AllUsers isn't there, so for this user
                    try { Remove-AppxPackage -Package $app } catch { Say "    Couldn't remove $app : $($_.Exception.Message)" 'Red' }
                }
                try {
                    Get-AppxProvisionedPackage -Online | Where-Object { $_.PackageName -eq $app } | Remove-AppxProvisionedPackage -Online | Out-Null
                } catch { }  # it wasn't provisioned
            }
            continue
        }

        Say "Sysprep didn't finish. What it said:" 'Red'
        if ($errors.Count -gt 0) {
            $errors | Select-Object -Last 8 | ForEach-Object { Say ('    ' + ($_ -replace '^\S+ \S+, Error\s+', '')) }
        } else {
            Say "    (no errors in its log; it ended with code $($p.ExitCode))"
        }
        Say "Its whole log: $log"
        return
    }
}
