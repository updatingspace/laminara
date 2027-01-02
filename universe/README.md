# Сборка Updating Universe

Код клиента расположен в `client/`, описания протокола в `proto/`. Версия лаунчера задаётся в `UNIVERSE_VERSION`, версия базового движка в `VERSION`. В `laminara.client.json` находятся публичный адрес сервиса и открытый ключ проверки обновлений.

Версия 2.7.8 собрана из коммита `4e92b26b2a`. Лаунчер проверяет содержимое файлов по подписанному манифесту. Если установленные моды целы, потеря индекса и кэша не требует их повторной загрузки. Локальная проверка показывает число файлов, а скорость появляется во время скачивания. В Linux лаунчер сохраняет последнюю проверенную копию обновления Stable и перед повторным использованием сверяет её с подписанным каталогом.

Сверяй версию и `sourceRevision` в [каталоге Stable](https://universe.updspace.com/releases.json). При повторной сборке идентификатор Git в диагностике, подпись и время упаковки могут отличаться. [Исходники 2.7.7](https://github.com/updatingspace/laminara/tree/fbcb6667640bab5ca11873650bcc333af57f460a).

## Локальная сборка

Понадобятся Git, Python 3, Rust stable с rustup и системный компилятор. Для Ubuntu 24.04 установи `build-essential pkg-config libfontconfig1-dev libxkbcommon-dev libdbus-1-dev`, для macOS нужны Xcode Command Line Tools, для Windows нужны MSVC Build Tools. Запусти команды из корня форка в Bash или Git Bash.

```sh
export LAMINARA_CLIENT_CONFIG="$PWD/universe/laminara.client.json"
export LAMINARA_PRODUCT_NAME="Updating Universe"
export LAMINARA_PUBLISHER="Updating Universe"
export UU_UPDATE_CHANNEL=stable
export MACOSX_DEPLOYMENT_TARGET=11.0
export CARGO_PROFILE_RELEASE_LTO=false
export SOURCE_SHA="$(git rev-parse HEAD)"
target="$(rustc -vV | sed -n 's/^host: //p')"
case "$target" in
  aarch64-apple-darwin) platform=mac-os-arm64 ;;
  x86_64-apple-darwin) platform=mac-os ;;
  x86_64-unknown-linux-gnu) platform=linux ;;
  x86_64-pc-windows-msvc) platform=windows-x64 ;;
  *) echo "Unsupported target $target"; exit 1 ;;
esac
(cd client && cargo test --locked --workspace) &&
(cd client && cargo build --locked --release --target "$target" -p laminara --bin laminara) &&
python3 universe/package.py . "$platform" "$target"
```

Запускай упаковку в чистом дереве без каталога `dist` и ранее созданного приложения. [GitHub Actions](../.github/workflows/universe.yml) содержит команды для четырёх платформ. Для Windows в CI используется Python из PATH, а путь к конфигурации передаётся в формате Windows.

## Проверка первого запуска в деморежиме

Из корня проекта выполни `cd client`, затем
`cargo run --locked -p laminara --bin laminara --features demo`.
Демоверсия использует вымышленные профили и останавливается перед запуском Minecraft.
Для чистой проверки задай новое значение переменной `LAMINARA_STORAGE_NAME`.

1. После входа нажми «Отправиться в AEF», затем «Выбрать набор».
2. Выбери «Детализация». Отключи миникарту. Проверь, что выбрался «Свой набор», а шейдеры остались включены.
3. Нажми «Сохранить и играть». На главном экране должно появиться сообщение демонстрационной сборки о запуске AEF. При повторном запуске вопрос о выборе набора не появляется.
4. Открой настройки с главного экрана. Выбери «Детализация» и проверь, что миникарта снова включена. Нажми «Сохранить». Настройки остаются открытыми, игра не запускается.

## Образ для Finder

Архив приложения в `dist/` нужен для обновления. Для первой установки на Mac используй образ диска. Выполни после упаковки приложения на macOS с Python 3.11.

```sh
python3.11 -m venv .venv-dmg
.venv-dmg/bin/pip install dmgbuild==2.0.0 ds-store==1.3.4 mac-alias==2.2.4
.venv-dmg/bin/dmgbuild -s universe/dmg_settings.py \
  -D "app=$PWD/Updating Universe.app" -D "background=$PWD/universe/dmg-background.png" \
  "Updating Universe" "dist/UpdatingUniverse-$platform.dmg"
hdiutil verify "dist/UpdatingUniverse-$platform.dmg"
```

Сборка для Mac использует локальную подпись ad hoc. Она не заверена Apple. Изменённые клиенты для собственного сервера собирай с его адресом и открытым ключом. Файлы мира и мод Dusk распространяются отдельно от приложения.

## Linux x86-64

Пакеты 2.7.8 используют тот же ELF, что и канал stable. Для запуска нужна glibc 2.39 или новее. Debian 13 и Ubuntu 24.04 поддерживают эту версию. Оба пакета добавляют ярлык в меню приложений и команду `updating-universe`. Первый запуск устанавливает рабочую копию в `$XDG_DATA_HOME/updating-universe/bin` или `~/.local/share/updating-universe/bin`. Лаунчер обновляет её без root. Удаление системного пакета оставляет пользовательские файлы.

Если после обновления лаунчер не открывается, закрой игру и лаунчер. Установи проверенный пакет нужной версии. В пакетах 2.7.8-1 в меню ярлыка можно выбрать «Восстановить из установленного пакета и запустить» или выполнить `updating-universe --repair` от обычного пользователя. Простая переустановка пакета сохраняет пользовательскую копию программы.

Восстановление запускает версию из системного пакета, даже если она старше. При замене прежний исполняемый файл остаётся в отдельной папке `.recovery.*` рядом с рабочей копией. Настройки, авторизация и файлы игры сохраняются. Обычный запуск продолжает использовать уже установленное пользователем обновление.

### Debian и Ubuntu

Из каталога `universe/linux` укажи проверенный бинарник релиза и каталог вывода. Понадобятся dpkg-deb и GNU coreutils.

```sh
./build-deb.sh ../../dist/UpdatingUniverse-linux ../../dist
sudo apt install ../../dist/updating-universe_2.7.8-1_amd64.deb
```

### Arch Linux

В каталоге `universe/linux` проверь PKGBUILD и выполни от обычного пользователя с установленным base-devel команду `makepkg -si`. Для сборки без загрузки помести бинарник релиза рядом с PKGBUILD под именем `UpdatingUniverse-linux-2.7.8`. Проверка SHA-256 обязательна в обоих случаях. Если пакет уже скачан с сайта, достаточно `sudo pacman -U ./updating-universe-bin-2.7.8-1-x86_64.pkg.tar.zst` из папки с файлом.

При выпуске следующей версии обнови UNIVERSE_VERSION, pkgver, адрес объекта и контрольные суммы PKGBUILD. Верни pkgrel в PKGBUILD и revision в build-deb.sh к 1 для новой версии приложения. Сохрани файлы пакетов отдельно от исходного бинарника, чтобы не менять формат подписанных обновлений.
