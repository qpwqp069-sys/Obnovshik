# Обновщик (Obnovshik)

Минималистичный менеджер установки, обновления и удаления популярных программ для Windows (x64) на базе **Tauri v2**, **Rust**, **React** и **Tailwind CSS**.

## Основные возможности

- **Быстрое локальное сканирование:** считывает ветки реестра `Uninstall` (`HKLM`, `HKLM\WOW6432Node`, `HKCU`, `HKCU\WOW6432Node`) и отслеживает портативные программы в папке «Загрузки» (`downloads_state.json`).
- **Глубокое определение версий:** при отсутствии `DisplayVersion` в реестре проверяет запасные поля (`Version`, `ProductVersion`, `Inno Setup: App Version`), извлекает версию из `DisplayName`, ищет исполняемый файл в подпапках (`InstallLocation`, пути деинсталлятора, `App Paths`) и читает версию напрямую из PE-ресурсов `.exe`.
- **Параллельная проверка обновлений:** получает актуальные версии через GitHub Releases API и официальные источники (`Everything`, `VLC media player`, `WizTree`) с контролем доверенных доменов и проверкой контрольных сумм SHA-256 там, где они предоставлены.
- **Просмотр списка изменений (Release Notes):** во вкладке «Доступны обновления» можно раскрыть описание релиза в отформатированном виде прямо внутри карточки (ленивая загрузка с кэшированием на сессию и кликабельными внешними ссылками).
- **Резервная версия (fallback) на GitHub:** если в свежем `latest`-релизе ещё нет нужного Windows-установщика, приложение находит предыдущий стабильный релиз с подходящим файлом и (при условии, что он новее установленного) предлагает установить или обновить его в один клик.
- **Массовое и одиночное обновление:** установка/обновление отдельной программы или пакетное обновление всех доступных версий кнопкой **«Обновить всё»** с отображением прогресса загрузки.
- **Контроль запущенных процессов:** перед установкой, обновлением или удалением проверяет активный процесс приложения и предлагает закрыть его.
- **Удаление программ:** встроенное удаление из реестра (MSI, Inno Setup, NSIS, интерактивные мастера) и удаление скачанных портативных сборок из «Загрузок» с двухступенчатым подтверждением («Удалить» → «Точно?»).
- **Удобная диагностика:** просмотр лога `%LOCALAPPDATA%\Obnovshik\obnovshik.log` прямо в окне программы и быстрый экспорт `.txt`-отчёта в «Загрузки» по кнопке **«Скачать лог»**.
- **Ссылки на первоисточники:** кликабельные ссылки на репозитории GitHub и официальные сайты прямо в карточках программ.

## Три режима установки

Поведение каждой программы настраивается через `install_mode` в `apps.json`:

1. **`silent` (тихая установка)** — скачивает `.exe` или `.msi` во временную папку и запускает установку/обновление без интерактивных окон с нужными CLI-ключами (по умолчанию, если заданы `silent_args` или маска `.msi`).
2. **`interactive` (родной мастер)** — скачивает установщик и открывает его стандартный графический мастер, ожидая завершения работы установщика (используется, например, для `AmneziaVPN`, где служба корректно обновляется штатным мастером).
3. **`download` (прямо в «Загрузки»)** — для портативных `.exe` утилит без инсталлятора (например, `Rufus`, `Antigravity Bypass Russia`). Скачивает файл с прогресс-баром напрямую в системную папку «Загрузки», запоминает установленную версию, удаляет устаревший файл после обновления и добавляет кнопку **«Открыть в папке»**.

## Удаление программ

- Для программ из реестра Windows используется `QuietUninstallString` (для Inno Setup автоматически приводятся флаги `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`), либо подбираются тихие аргументы для MSI / NSIS / Inno Setup на основе `UninstallString`. Для интерактивных установщиков открывается штатный деинсталлятор.
- После удаления статус программы обновляется только после реального исчезновения записи из реестра или удаления файла с диска.
- Для портативных программ режима `download` файл аккуратно удаляется из папки «Загрузки», а запись очищается из `downloads_state.json`.

## Каталог программ (`apps.json`)

| Программа | Категория | Режим | Источник |
| --- | --- | --- | --- |
| Notepad++ | Разработка | `silent` | `notepad-plus-plus/notepad-plus-plus` |
| Git for Windows | Разработка | `silent` | `git-for-windows/git` |
| ShareX | Утилиты | `silent` | `ShareX/ShareX` |
| 7-Zip | Утилиты | `silent` | `ip7z/7zip` |
| Microsoft PowerToys | Утилиты | `silent` | `microsoft/PowerToys` |
| CopyQ | Утилиты | `silent` | `hluk/CopyQ` |
| Bulk Crap Uninstaller | Утилиты | `silent` | `BCUninstaller/Bulk-Crap-Uninstaller` |
| RustArch | Утилиты | `silent` | `qpwqp069-sys/RustArch` |
| Rufus | Утилиты | `download` | `pbatard/rufus` |
| Fan Control | Утилиты | `silent` | `Rem0o/FanControl.Releases` |
| Everything | Утилиты | `silent` | `voidtools.com` |
| WizTree | Утилиты | `silent` | `diskanalyzer.com` |
| Telegram Desktop | Интернет | `silent` | `telegramdesktop/tdesktop` |
| LocalSend | Интернет | `silent` | `localsend/localsend` |
| Antigravity Bypass Russia | Интернет | `download` | `vezlin1/antigravity-bypass-russia` |
| qBittorrent | Интернет | `silent` | `qbittorrent/qBittorrent` |
| OBS Studio | Медиа | `silent` | `obsproject/obs-studio` |
| Audacity | Медиа | `silent` | `audacity/audacity` |
| HandBrake | Медиа | `silent` | `HandBrake/HandBrake` |
| VLC media player | Медиа | `silent` | `videolan.org` |
| KeePassXC | Безопасность | `silent` | `keepassxreboot/keepassxc` |
| AmneziaVPN | Безопасность | `interactive` | `amnezia-vpn/amnezia-client` |
| Playnite | Игры | `silent` | `JosefNemec/Playnite` |

> Каталог вшит в бинарник и также читается из внешнего файла `apps.json` рядом с `obnovshik.exe` (по умолчанию в `C:\Program Files\Obnovshik`), поэтому список можно дополнять без пересборки.

## Установка из Releases

1. Откройте [последний релиз на GitHub](https://github.com/qpwqp069-sys/Obnovshik/releases/latest) и скачайте установщик `Obnovshik-Setup-*.exe`.
2. Запустите установщик (требуются права администратора и 64-разрядная Windows 10/11).
3. Если в системе отсутствует **Microsoft Edge WebView2 Runtime**, установщик предупредит об этом и предложит открыть страницу загрузки.

## Сборка из исходников

### Требования

- **Windows 10/11 (x64)**
- **Node.js** (18+) и **npm**
- **Rust** (`stable` toolchain с MSVC) и **Microsoft Edge WebView2 Runtime**
- Для сборки установщика (`.exe`): **Inno Setup 6** (`ISCC.exe`) и **Windows SDK** (`mt.exe` для проверки манифеста `requireAdministrator`)

### Команды

```powershell
# Установка JS-зависимостей
npm install

# Запуск в режиме разработки
npm run tauri dev

# Запуск модульных тестов Rust
cd src-tauri
cargo test
cd ..

# Сборка фронтенда и релизного установщика dist-installer\Obnovshik-Setup-<version>.exe
npm run build:installer
```

## Структура проекта

- `src/` — фронтенд на React + TypeScript + Tailwind CSS v4.
- `src-tauri/` — бэкенд на Rust (работа с реестром Windows, Win32 API, скачивание, проверка SHA-256, логирование, управление процессами и установщиками).
- `apps.json` — декларативный каталог отслеживаемых программ и источников.
- `installer/setup.iss` — сценарий Inno Setup 6.
- `scripts/build-installer.ps1` — автоматическая сборка релиза, проверка манифеста администратора и компиляция установщика.

## Лицензия

Проект распространяется под лицензией [MIT](LICENSE).
