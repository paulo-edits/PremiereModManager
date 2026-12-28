$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

if (-not (Get-Command link.exe -ErrorAction SilentlyContinue)) {
    $vcvars = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
    if (Test-Path $vcvars) {
        $envOut = cmd /c "`"$vcvars`" >nul && set"
        foreach ($line in $envOut) {
            if ($line -match "^([^=]+)=(.*)$") {
                Set-Item -Path "Env:$($matches[1])" -Value $matches[2]
            }
        }
    }
}

Write-Host "==> Rodando testes unitarios (pmm_core)..." -ForegroundColor Cyan
cargo test -p pmm_core
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> Compilando release..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Copy-Item -Force "$PSScriptRoot\pmm_config.ini" "$PSScriptRoot\target\release\pmm_config.ini"
if (Test-Path "$PSScriptRoot\mods") {
    Copy-Item -Recurse -Force "$PSScriptRoot\mods" "$PSScriptRoot\target\release\"
}
if (Test-Path "$PSScriptRoot\sdk") {
    Copy-Item -Recurse -Force "$PSScriptRoot\sdk" "$PSScriptRoot\target\release\"
}
Write-Host ""
Write-Host "PremiereModManager pronto em: $PSScriptRoot\target\release" -ForegroundColor Green
Get-ChildItem "$PSScriptRoot\target\release" -Include "pmm.exe","pmm_runtime.dll","pmm_config.ini" -File -Recurse -Depth 0 | Select-Object Name, Length
