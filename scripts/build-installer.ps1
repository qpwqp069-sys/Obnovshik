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
    if ($cargoTomlRaw -match '(?ms)^\[package\]\s*(?:(?!^\[).)*?^version\s*=\s*"([^"]+)"') {
        $cargoVersion = $Matches[1]
    } else {
        throw "Не удалось определить version в секции [package] файла src-tauri\Cargo.toml"
    }
    $appTsxRaw = Get-Content -Raw -Encoding UTF8 (Join-Path $projectRoot "src\App.tsx")
    if ($appTsxRaw -match '\[appVersion,\s*setAppVersion\]\s*=\s*useState(?:<[^>]+>)?\(\s*["'']([^"'']+)["'']\s*\)') {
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

    Write-Host "==> [1/4] Проверка валидности каталога apps.json (cargo test --lib config::tests)..." -ForegroundColor Cyan
    Push-Location (Join-Path $projectRoot "src-tauri")
    try {
        cargo test --lib config::tests
        if ($LASTEXITCODE -ne 0) {
            throw "Ошибка проверки apps.json / config::tests (код $LASTEXITCODE)."
        }
    }
    finally {
        Pop-Location
    }

    Write-Host "==> [2/4] Сборка фронтенда (beforeBuildCommand) и релизного бинарника Tauri (npx.cmd tauri build --no-bundle)..." -ForegroundColor Cyan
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
        Sort-Object {
            $verName = Split-Path (Split-Path $_.DirectoryName -Parent) -Leaf
            $parsed = $null
            if ([version]::TryParse($verName, [ref]$parsed)) { $parsed } else { [version]"0.0.0.0" }
        }, FullName |
        Select-Object -Last 1 -ExpandProperty FullName
    if ($mtExe) {
        $tempManifest = Join-Path ([System.IO.Path]::GetTempPath()) "obnovshik-manifest-check-$PID.xml"
        try {
            & $mtExe -nologo -inputresource:"$releaseExe;#1" -out:"$tempManifest"
            if ($LASTEXITCODE -ne 0 -or -not (Test-Path $tempManifest)) {
                throw "Не удалось извлечь встроенный манифест из $releaseExe"
            }
            $manifestContent = Get-Content -Raw -Encoding UTF8 $tempManifest
            if ($manifestContent -notmatch 'level\s*=\s*["'']requireAdministrator["'']') {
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
            "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
        )
        foreach ($candidate in $candidates) {
            if ($candidate -and (Test-Path $candidate)) {
                $isccPath = $candidate
                break
            }
        }
    }

    if (-not $isccPath) {
        throw "ISCC.exe (Inno Setup 6.3+) не найден ни в PATH, ни в стандартных каталогах установки."
    }

    $isccDir = (Split-Path -Parent $isccPath).TrimEnd('\')
    $minInnoVersion = [version]"6.3"
    $detectedInnoVersion = $null

    $isccItem = Get-Item $isccPath -ErrorAction SilentlyContinue
    if ($isccItem) {
        foreach ($verCandidate in @($isccItem.VersionInfo.ProductVersion, $isccItem.VersionInfo.FileVersion)) {
            if ($verCandidate -match '(\d+\.\d+(?:\.\d+)?)') {
                $parsed = $null
                if ([version]::TryParse($Matches[1], [ref]$parsed) -and $parsed.Major -gt 0) {
                    $detectedInnoVersion = $parsed
                    break
                }
            }
        }
    }

    if (-not $detectedInnoVersion) {
        $uninstallRoots = @(
            "HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
            "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
            "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*"
        )
        $regEntry = Get-ItemProperty $uninstallRoots -ErrorAction SilentlyContinue |
            Where-Object {
                $_.InstallLocation -and ($_.InstallLocation.TrimEnd('\') -ieq $isccDir) -and $_.DisplayVersion
            } |
            Select-Object -First 1
        if ($regEntry -and $regEntry.DisplayVersion -match '(\d+\.\d+(?:\.\d+)?)') {
            $parsed = $null
            if ([version]::TryParse($Matches[1], [ref]$parsed) -and $parsed.Major -gt 0) {
                $detectedInnoVersion = $parsed
            }
        }
    }

    if (-not $detectedInnoVersion) {
        $uninsExe = Join-Path $isccDir "unins000.exe"
        if (Test-Path $uninsExe) {
            $uninsVer = (Get-Item $uninsExe).VersionInfo.ProductVersion
            if ($uninsVer -match '(\d+\.\d+(?:\.\d+)?)') {
                $parsed = $null
                if ([version]::TryParse($Matches[1], [ref]$parsed) -and $parsed.Major -gt 0) {
                    $detectedInnoVersion = $parsed
                }
            }
        }
    }

    if (-not $detectedInnoVersion) {
        $whatsNew = Join-Path $isccDir "whatsnew.htm"
        if (Test-Path $whatsNew) {
            $whatsNewMatch = Select-String -Path $whatsNew -Pattern '<summary>Inno Setup (\d+\.\d+(?:\.\d+)?)</summary>' | Select-Object -First 1
            if ($whatsNewMatch -and $whatsNewMatch.Matches[0].Groups[1].Value) {
                $parsed = $null
                if ([version]::TryParse($whatsNewMatch.Matches[0].Groups[1].Value, [ref]$parsed) -and $parsed.Major -gt 0) {
                    $detectedInnoVersion = $parsed
                }
            }
        }
    }

    if ($detectedInnoVersion) {
        if ($detectedInnoVersion -lt $minInnoVersion) {
            throw "Обнаружен Inno Setup $detectedInnoVersion ($isccPath), но для сборки требуется Inno Setup 6.3 или выше (поддержка x64compatible)."
        }
        Write-Host "    Найден компилятор Inno Setup ${detectedInnoVersion}: $isccPath" -ForegroundColor DarkGray
    } else {
        $banner = cmd.exe /c "`"$isccPath`" 2>&1" | Out-String
        if ($banner -notmatch 'Inno Setup 6') {
            throw "Несовместимая версия Inno Setup ($isccPath). Требуется Inno Setup 6.3 или выше."
        }
        Write-Host "    Предупреждение: не удалось точно определить минорную версию Inno Setup ($isccPath); требуется версия 6.3+." -ForegroundColor Yellow
    }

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
