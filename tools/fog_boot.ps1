# Boot a RAM-only image onto the Redmi 10C and wait for the phone to come back
# to Android.
#
# Xiaomi's ABL fastboot wedges now and then: the process sits in "Sending" or
# prints nothing at all, and the only cure is to reset the USB state by
# rebooting the target back into fastboot. This wrapper bounds every step so a
# wedged transfer becomes a retry instead of a hang.

param(
    [Parameter(Mandatory = $true)][string]$Image,
    [int]$TimeoutSeconds = 90,
    [int]$Attempts = 3
)

$ErrorActionPreference = 'Continue'
$env:PATH = "$env:PATH;$env:LOCALAPPDATA\Android\Sdk\platform-tools"

function Invoke-Bounded {
    param([string]$Exe, [string[]]$Arguments, [int]$Seconds)
    $process = Start-Process -FilePath $Exe -ArgumentList $Arguments -NoNewWindow -PassThru `
        -RedirectStandardOutput "$env:TEMP\fog-boot.out" -RedirectStandardError "$env:TEMP\fog-boot.err"
    if (-not $process.WaitForExit($Seconds * 1000)) {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        return @{ Code = -1; Out = "TIMEOUT after $Seconds s" }
    }
    $out = (Get-Content "$env:TEMP\fog-boot.out" -Raw) + (Get-Content "$env:TEMP\fog-boot.err" -Raw)
    return @{ Code = $process.ExitCode; Out = ($out -replace "\s+", " ").Trim() }
}

function Get-Devices {
    param([string]$Tool)
    $result = Invoke-Bounded -Exe $Tool -Arguments @('devices') -Seconds 20
    return ($result.Out -split "\s+") | Where-Object { $_ -match '^\S+$' -and $_ -ne 'devices' }
}

Stop-Process -Name fastboot -Force -ErrorAction SilentlyContinue
Stop-Process -Name adb -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2

for ($attempt = 1; $attempt -le $Attempts; $attempt++) {
    "attempt $attempt"

    # Get the target into fastboot through whichever channel answers.
    if ((Invoke-Bounded -Exe 'fastboot' -Arguments @('devices') -Seconds 15).Out -match 'fastboot') {
        $null = Invoke-Bounded -Exe 'fastboot' -Arguments @('reboot-bootloader') -Seconds 25
    } else {
        $null = Invoke-Bounded -Exe 'adb' -Arguments @('reboot', 'bootloader') -Seconds 25
    }

    $ready = $false
    for ($i = 0; $i -lt 30; $i++) {
        Start-Sleep -Seconds 2
        if ((Invoke-Bounded -Exe 'fastboot' -Arguments @('devices') -Seconds 15).Out -match 'fastboot') {
            $ready = $true
            break
        }
    }
    if (-not $ready) {
        "no fastboot device"
        continue
    }

    $boot = Invoke-Bounded -Exe 'fastboot' -Arguments @('boot', $Image) -Seconds $TimeoutSeconds
    "fastboot boot: $($boot.Out)"
    if ($boot.Out -match 'Finished\. Total time') {
        "booted"
        exit 0
    }
}
"gave up after $Attempts attempts"
exit 1
