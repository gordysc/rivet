# Registers or removes the per-user `rivet://` URL scheme in Windows HKCU.
#
# Run without administrator privileges from the extracted Rivet folder:
#   pwsh -File register-rivet-scheme.ps1
# To remove the registration:
#   pwsh -File register-rivet-scheme.ps1 -Unregister
param(
    [switch]$Unregister
)

$ErrorActionPreference = 'Stop'

$baseKey = 'HKCU:\Software\Classes\rivet'

if ($Unregister) {
    if (Test-Path $baseKey) {
        Remove-Item -Path $baseKey -Recurse -Force
    }
    Write-Output 'Removed rivet:// URL scheme registration for the current user.'
    exit 0
}

$exe = Join-Path $PSScriptRoot 'rivet.exe'
if (-not (Test-Path $exe)) {
    [Console]::Error.WriteLine("Could not find rivet.exe next to this script ($exe).")
    exit 1
}
$exe = (Resolve-Path $exe).Path

New-Item -Path $baseKey -Force | Out-Null
Set-ItemProperty -Path $baseKey -Name '(Default)' -Value 'URL:Rivet Protocol'
Set-ItemProperty -Path $baseKey -Name 'URL Protocol' -Value ''

$iconKey = Join-Path $baseKey 'DefaultIcon'
New-Item -Path $iconKey -Force | Out-Null
Set-ItemProperty -Path $iconKey -Name '(Default)' -Value "`"$exe`",0"

$cmdKey = Join-Path $baseKey 'shell\open\command'
New-Item -Path $cmdKey -Force | Out-Null
Set-ItemProperty -Path $cmdKey -Name '(Default)' -Value "`"$exe`" `"%1`""

Write-Output "Registered rivet:// URL scheme for $exe."
