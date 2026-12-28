$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$version = "1.0.0"

Write-Host "==> 1/3 Compilando release..." -ForegroundColor Cyan
& "$PSScriptRoot\build.ps1"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$distDir = Join-Path $PSScriptRoot "dist"
$stageDir = Join-Path $distDir "PremiereMods-$version-portable-win64"

if (Test-Path $distDir) {
    Remove-Item -Recurse -Force $distDir
}
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Write-Host "==> 2/3 Gerando pacote portatil (.zip)..." -ForegroundColor Cyan
Copy-Item -Force "$PSScriptRoot\target\release\pmm.exe" $stageDir
Copy-Item -Force "$PSScriptRoot\target\release\pmm_runtime.dll" $stageDir
Copy-Item -Force "$PSScriptRoot\target\release\pmm_config.ini" $stageDir
Copy-Item -Recurse -Force "$PSScriptRoot\target\release\mods" "$stageDir\mods"
Copy-Item -Recurse -Force "$PSScriptRoot\target\release\sdk" "$stageDir\sdk"

$zipPath = Join-Path $distDir "PremiereMods-$version-portable-win64.zip"
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory($stageDir, $zipPath, [System.IO.Compression.CompressionLevel]::Optimal, $false)
Remove-Item -Recurse -Force $stageDir

Write-Host "==> 3/3 Gerando instalador Windows (Inno Setup)..." -ForegroundColor Cyan
$iscc = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
if (-not (Test-Path $iscc)) {
    Write-Warning "Inno Setup 6 nao encontrado em $iscc. Apenas o ZIP portatil foi gerado."
} else {
    & $iscc "$PSScriptRoot\installer\PremiereMods.iss"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host ""
Write-Host "Pacotes prontos em: $distDir" -ForegroundColor Green
Get-ChildItem $distDir -File | Select-Object Name, @{Name="SizeKB";Expression={[math]::Round($_.Length / 1KB, 1)}}
