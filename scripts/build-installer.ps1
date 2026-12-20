[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"

$projectRoot = Split-Path -Parent $PSScriptRoot
Push-Location $projectRoot

try {
    $issPath = Join-Path $projectRoot "installer\setup.iss"
    $issContent = Get-Content -Raw -Encoding UTF8 $issPath
    if ($issContent -match '#define\s+MyAppVersion\s+"([^"]+)"') {
        $appVersion = $Matches[1]
    } else {
        throw "Не удалось определить MyAppVersion в $issPath"
    }

    Write-Host "==> [0/4] Проверка совпадения версий во всех файлах проекта ($appVersion)..." -ForegroundColor Cyan
    $packageJson = Get-Content -Raw -Encoding UTF8 (Join-Path $projectRoot "package.json") | ConvertFrom-Json
    $tauriConf = Get-Content -Raw -Encoding UTF8 (Join-Path $projectRoot "src-tauri\tauri.conf.json") | ConvertFrom-Json
    $cargoTomlRaw = Get-Content -Raw -Encoding UTF8 (Join-Path $projectRoot "src-tauri\Cargo.toml")
    if ($cargoTomlRaw -match '(?m)^version\s*=\s*"([^"]+)"') {
        $cargoVersion = $Matches[1]
    } else {
        throw "Не удалось определить version в src-tauri\Cargo.toml"
    }
    $appTsxRaw = Get-Content -Raw -Encoding UTF8 (Join-Path $projectRoot "src\App.tsx")
    if ($appTsxRaw -match '\[appVersion,\s*setAppVersion\]\s*=\s*useState\("([^"]+)"\)') {
        $appTsxVersion = $Matches[1]
    } else {
        throw "Не удалось определить fallback-версию appVersion в src\App.tsx"
    }

    $versionMismatches = @()
    if ($packageJson.version -ne $appVersion) { $versionMismatches += "package.json=$($packageJson.version)" }
    if ($tauriConf.version -ne $appVersion) { $versionMismatches += "src-tauri/tauri.conf.json=$($tauriConf.version)" }
    if ($cargoVersion -ne $appVersion) { $versionMismatches += "src-tauri/Cargo.toml=$cargoVersion" }
    if ($appTsxVersion -ne $appVersion) { $versionMismatches += "src/App.tsx=$appTsxVersion" }
    if ($versionMismatches.Count -gt 0) {
        throw "Несовпадение версий! Ожидалось $appVersion (installer/setup.iss), обнаружено: $($versionMismatches -join ', ')"
    }
    Write-Host "    Версии синхронизированы: $appVersion" -ForegroundColor Green

    Write-Host "==> [1/4] Сборка фронтенда (npm run build)..." -ForegroundColor Cyan
    npm run build
    if ($LASTEXITCODE -ne 0) {
        throw "Ошибка сборки фронтенда (код $LASTEXITCODE)."
    }

    Write-Host "==> [2/4] Сборка релизного бинарника Tauri (npx tauri build --no-bundle)..." -ForegroundColor Cyan
    npx.cmd tauri build --no-bundle
    if ($LASTEXITCODE -ne 0) {
        throw "Ошибка релизной сборки Tauri (код $LASTEXITCODE)."
    }

    $releaseExe = Join-Path $projectRoot "src-tauri\target\release\obnovshik.exe"
    if (-not (Test-Path $releaseExe)) {
        throw "Не найден релизный бинарник: $releaseExe"
    }

    Write-Host "==> [3/4] Проверка манифеста администратора в релизном .exe..." -ForegroundColor Cyan
    $mtExe = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\mt.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName |
        Select-Object -Last 1 -ExpandProperty FullName
    if ($mtExe) {
        $tempManifest = Join-Path ([System.IO.Path]::GetTempPath()) "obnovshik-manifest-check-$PID.xml"
        try {
            & $mtExe -nologo -inputresource:"$releaseExe;#1" -out:"$tempManifest"
            if ($LASTEXITCODE -ne 0 -or -not (Test-Path $tempManifest)) {
                throw "Не удалось извлечь встроенный манифест из $releaseExe"
            }
            $manifestContent = Get-Content -Raw -Encoding UTF8 $tempManifest
            if ($manifestContent -notmatch 'level="requireAdministrator"') {
                throw "Во встроенном манифесте отсутствует level=""requireAdministrator""!"
            }
            Write-Host "    Манифест requireAdministrator подтвержден." -ForegroundColor Green
        }
        finally {
            Remove-Item -Path $tempManifest -ErrorAction SilentlyContinue
        }
    } else {
        throw "mt.exe не найден в Windows Kits; проверка обязательного манифеста requireAdministrator невозможна."
    }

    Write-Host "==> [4/4] Поиск Inno Setup Compiler (ISCC.exe) и сборка установщика..." -ForegroundColor Cyan
    $isccPath = $null
    $cmdIscc = Get-Command iscc -ErrorAction SilentlyContinue
    if ($cmdIscc) {
        $isccPath = $cmdIscc.Source
    }

    if (-not $isccPath) {
        $candidates = @(
            "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
            "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
            "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
            "${env:ProgramFiles(x86)}\Inno Setup 5\ISCC.exe",
            "$env:ProgramFiles\Inno Setup 5\ISCC.exe"
        )
        foreach ($candidate in $candidates) {
            if ($candidate -and (Test-Path $candidate)) {
                $isccPath = $candidate
                break
            }
        }
    }

    if (-not $isccPath) {
        throw "ISCC.exe (Inno Setup) не найден ни в PATH, ни в стандартных каталогах установки."
    }

    Write-Host "    Найден компилятор: $isccPath" -ForegroundColor DarkGray
    & $isccPath $issPath
    if ($LASTEXITCODE -ne 0) {
        throw "Ошибка сборки установщика Inno Setup (код $LASTEXITCODE)."
    }

    $installerExe = Join-Path $projectRoot "dist-installer\Obnovshik-Setup-$appVersion.exe"
    if (-not (Test-Path $installerExe)) {
        throw "Установщик не найден по ожидаемому пути: $installerExe"
    }

    Write-Host ""
    Write-Host "Готово! Установщик успешно собран:" -ForegroundColor Green
    Write-Host "  $installerExe" -ForegroundColor White
}
finally {
    Pop-Location
}
