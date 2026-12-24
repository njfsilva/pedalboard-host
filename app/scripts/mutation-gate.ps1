# Runs the cargo-mutants gate and fails unless the viable-mutant kill rate reaches the target.
param(
    [double]$MinimumKillRate = 90.0,
    [switch]$List
)

$ErrorActionPreference = 'Stop'
$app = Split-Path -Parent $PSScriptRoot
$settingsFile = Join-Path $app 'settings.json'
$hadSettingsFile = Test-Path $settingsFile
$settingsBackup = if ($hadSettingsFile) { Join-Path $env:TEMP "pedalboard-mutation-settings-$PID.json" } else { $null }
if ($hadSettingsFile) {
    Copy-Item -Force $settingsFile $settingsBackup
}
Push-Location $app
try {
    if ($List) {
        cargo mutants --list
        exit $LASTEXITCODE
    }

    $out = Join-Path $app 'mutants.out'
    Remove-Item -Recurse -Force $out -ErrorAction SilentlyContinue
    cargo mutants --in-place
    $code = $LASTEXITCODE
    $outcomesPath = Join-Path $out 'outcomes.json'
    if (-not (Test-Path $outcomesPath)) {
        Write-Error "cargo-mutants did not write $outcomesPath (exit code $code)."
        exit 1
    }

    $report = Get-Content $outcomesPath -Raw | ConvertFrom-Json
    $mutants = @($report.outcomes | Where-Object { $null -ne $_.scenario.Mutant })
    $caught = @($mutants | Where-Object { $_.summary -eq 'CaughtMutant' }).Count
    $unviable = @($mutants | Where-Object { $_.summary -eq 'Unviable' }).Count
    $missed = @($mutants | Where-Object { $_.summary -eq 'MissedMutant' }).Count
    $viable = $mutants.Count - $unviable
    $rate = if ($viable -gt 0) { 100.0 * $caught / $viable } else { 0.0 }
    Write-Host ("Mutation kill rate: {0:N1}% ({1}/{2} viable; {3} missed; {4} unviable)" -f $rate, $caught, $viable, $missed, $unviable)
    if ($viable -eq 0 -or $rate -lt $MinimumKillRate) {
        Write-Error ("Mutation kill rate {0:N1}% is below {1:N1}%." -f $rate, $MinimumKillRate)
        exit 1
    }
} finally {
    # A mutant in dir() can make tests using the real settings path write or overwrite this file.
    if ($hadSettingsFile) {
        $restored = $false
        try {
            Copy-Item -Force -ErrorAction Stop $settingsBackup $settingsFile
            $restored = (Get-FileHash $settingsBackup).Hash -eq (Get-FileHash $settingsFile).Hash
        } catch {
            $restored = $false
        }
        if ($restored) {
            Remove-Item -Force $settingsBackup -ErrorAction SilentlyContinue
        } else {
            Write-Warning "Could not restore $settingsFile; original backup kept at $settingsBackup."
        }
    } elseif (Test-Path $settingsFile) {
        Remove-Item -Force $settingsFile -ErrorAction SilentlyContinue
    }
    Pop-Location
}
