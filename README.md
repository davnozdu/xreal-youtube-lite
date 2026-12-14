# XREAL YouTube Lite

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

Клиент для Linux ARM64 на XREAL One Pro. Принимает ссылку или ID одного ролика. Команда `describe` получает название и полное описание по HTTPS. После входа она использует YouTube Data API, а без учётной записи читает публичную страницу ролика. `search` ищет через аккаунт, а без входа — через `yt-dlp`. `play` играет ролик потоком: подписанные адреса googlevideo идут через локальный прокси в `xreal_miniplay` с аппаратным декодированием; если поток не поднялся, клиент скачивает дорожки и играет файл.

## Профиль воспроизведения

- H.264 (AVC, `avc1`) и AAC (`mp4a`) по HTTPS. Если доступные 60 кадр/с идут отдельным MP4, плеер получает исходный M4A через `--audio-url`.
- До 1080p. Сначала берётся максимальное разрешение (1080p, если его нет — ниже), и только при равном разрешении предпочитается частота не выше `XREAL_YT_FPS_MAX` (по умолчанию 30 кадр/с). Если 1080p у ролика есть только в 60 кадр/с, берётся он, а не 720p30. Потоки с неизвестной частотой исключаются.
- Если YouTube указывает языковые варианты, принимается только дорожка, отмеченная как оригинальная (`language_preference = 10`). У роликов без дублей yt-dlp не ставит эту отметку вовсе — тогда берётся AAC-дорожка, язык которой совпадает с языком ролика.
- Одна версия видео на весь ролик. Если исходный поток YouTube имеет переменный битрейт, MP4 сохраняет его.
- Потоковое воспроизведение. `play` получает у yt-dlp подписанные адреса googlevideo и отдаёт их плееру через HTTP-прокси на самих очках. Прокси открывает HTTPS и передаёт Range-запросы, нужные для перемотки. Если поток не стартовал, клиент может скачать дорожки и открыть файл. Режим скачивания принудительно включается через `XREAL_YT_STREAM=0`.
- При старте прокси ждёт, пока в памяти накопится 1,5 МиБ видео, или отдаёт всё полученное через 4 секунды после HTTP-заголовков. Это даёт плееру запас на первые кадры. Для сравнения на том же ролике задайте `XREAL_YT_PREBUFFER=0`.
- Позиция запоминается: `state/positions.json`, продолжение с `--start-ms` (пишется каждые 5 с и на паузе, у конца ролика запись удаляется).
- Миниатюры, браузер, перекодирование и склейка дорожек не требуются. Лимит 192 МиБ на дорожку действует только в режиме скачивания. Если для ролика нет подходящего H.264 и оригинального AAC, команда завершится с ошибкой.
- YouTube отдаёт H.264. Определить, был ли конкретный поток закодирован библиотекой x264, по формату нельзя.

## Установка на очки

1. Скопируйте `xreal-yt` в отдельную папку на флеш-памяти, например `/usrdata/opt/xreal-youtube-lite`.
2. Положите собранный ARM64-бинарник `xreal-yt-meta` рядом с `xreal-yt`. Он получает описание и проверяет форматы для воспроизведения.
3. Для `play` вложенная папка `runtime/` должна содержать распакованный [yt-dlp Linux ARM64](https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux_aarch64.zip) (включая его `_internal/`) и [QuickJS-NG Linux ARM64](https://github.com/quickjs-ng/quickjs/releases/latest/download/qjs-linux-aarch64), переименованный в `qjs`. Файлы `xreal-yt`, `runtime/qjs` и `runtime/yt-dlp_linux_aarch64` должны быть исполняемыми.
4. Для `play` нужен установленный [xreal_miniplay](https://github.com/davnozdu/xreal-one-pro-player). В текущей сборке лаунчера он находится в `/usrdata/opt/packages/player/xreal_miniplay`.

```sh
cd /usrdata/opt/xreal-youtube-lite
./xreal-yt describe aqz-KE-bpKQ
./xreal-yt play aqz-KE-bpKQ
```

При запуске из SSH закройте меню лаунчера. Плеер временно освобождает дисплей от Pilot и восстанавливает его после выхода.

## Пункт «YouTube Local» в меню очков

Меню на очках — это тот же клиент XREAL Plex в режиме `--youtube-local` (`portal/local.inc`):
экран, кнопки, экранная клавиатура и OSD берутся у него, а работу выполняет `xreal-yt` на самих
очках. Пункты меню: воспроизведение по URL/ID, поиск, вход по коду, переключатель SponsorBlock.

Сборка портала на Mac (нужен клон `xreal-plex` и, если нет aarch64-sysroot, `zig`):

```sh
python3 portal/build.py ../xreal-plex
```

Скрипт берёт xreal-plex на коммите `7ff8082`, вставляет `local.inc` и падает, если локальный режим
не попал в бинарник (обычная ошибка — правки `main.c` перестали совпадать после обновления
upstream). Линковка идёт через заглушки glibc 2.17, поэтому бинарник работает на glibc 2.25 очков.

Раскладка на очках:

```text
/usrdata/opt/packages/youtube-local/
├── xreal_plex        # portal/build.py --output target/xreal_plex-local
├── xreal-yt          # этот репозиторий
├── xreal-yt-meta     # статический aarch64-musl
├── app.conf          # name=YouTube Local, args=--youtube-local
├── runtime/          # yt-dlp + qjs
└── state/            # oauth.json, cookies.txt, sponsorblock
```

После копирования запустите `/usrdata/opt/lib/scan_apps.sh` — иначе пункта не будет в меню.

Очкам нужен доступ к YouTube по HTTPS и рабочий DNS. При подключении по USB ноутбук может предоставить сети очков шлюз или HTTPS-туннель. Для прокси с поддержкой CONNECT передайте его адрес в `XREAL_YT_PROXY`.

Путь к нативному описанию задаёт `XREAL_YT_META`. Путь к плееру задаёт `XREAL_YT_PLAYER`, к исполняемым файлам — `XREAL_YT_DLP` и `XREAL_YT_QJS`. По умолчанию временные файлы лежат на флеш-памяти в `/media_data`. Можно задать другой каталог через `XREAL_YT_CACHE` или указать `XREAL_YT_CACHE=ram` для коротких роликов. В режиме RAM клиент использует `/tmp` и ограничивает дорожки 12 МиБ каждая. Временные файлы удаляются при выходе клиента.

## Учётная запись и история

Для первого входа включите YouTube Data API в Google Cloud и используйте OAuth-клиент типа TVs and Limited Input devices. Введите выданный командой код в браузере по адресу с экрана.

```sh
XREAL_YT_CLIENT_ID=... XREAL_YT_CLIENT_SECRET=... ./xreal-yt login
./xreal-yt import-cookies /path/to/cookies.txt
```

Команда сохраняет данные OAuth в `state/oauth.json` и обновляет токен автоматически. Файл Netscape cookies копируется в `state/cookies.txt`. Оба файла остаются на внутренней флеш-памяти и имеют права `0600`. Путь к каталогу можно изменить через `XREAL_YT_STATE`. Повторный вход нужен, если Google отзовёт доступ. Браузерные cookies могут потребовать нового экспорта после истечения сессии.

OAuth используется для доступа к метаданным от имени учётной записи. Cookies позволяют `yt-dlp` работать с браузерной сессией и отмечать просмотр после успешного выхода плеера. Используйте cookies той же учётной записи. Отметка целого просмотра не хранит позицию воспроизведения.

Без входа клиент всё равно работает: `describe` читает публичную страницу ролика, а `search` отвечает через `yt-dlp` (`ytsearch8`). Вход нужен для выдачи от аккаунта и истории. В меню очков код входа (`youtube.com/device`) показывается на экране — команда `login-portal` печатает строку `CODE<TAB>адрес<TAB>код`, её разбирает `portal/local.inc`.

## SponsorBlock

```sh
XREAL_YT_SPONSORBLOCK=1 ./xreal-yt play VIDEO_ID
```

Список рекламных сегментов запрашивается при получении форматов. Плеер выполняет перемотку через свой канал управления. Дорожки не перезаписываются. Если запрос списка не удался, клиент повторяет получение форматов без SponsorBlock.

## Сборка `xreal-yt-meta` на Mac

Нужны Rust (rustup) и Zig. Цель `aarch64-unknown-linux-musl` даёт статический бинарник для очков.

```sh
rustup target add aarch64-unknown-linux-musl
cross_dir=$(mktemp -d)
cat > "$cross_dir/arm64-cc" <<'SH'
#!/bin/sh
exec zig cc "$@" -target aarch64-linux-musl
SH
chmod +x "$cross_dir/arm64-cc"
cat > "$cross_dir/arm64-ar" <<'SH'
#!/bin/sh
exec zig ar "$@"
SH
chmod +x "$cross_dir/arm64-ar"
host_target=$(rustc -vV | sed -n 's/^host: //p')
rust_lld="$(rustc --print sysroot)/lib/rustlib/$host_target/bin/rust-lld"
CC_aarch64_unknown_linux_musl="$cross_dir/arm64-cc" \
  AR_aarch64_unknown_linux_musl="$cross_dir/arm64-ar" \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$rust_lld" \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS='-C linker-flavor=ld.lld' \
  cargo build --release --locked --target aarch64-unknown-linux-musl
```

Бинарник находится в `target/aarch64-unknown-linux-musl/release/xreal-yt-meta`.

## Поддержать проект

Проект делается в свободное время и бесплатно. Если он сэкономил вам время — можно отблагодарить:

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

Спонсорство по желанию: код и релизы остаются открытыми для всех.
