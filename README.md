# XREAL YouTube Lite

Клиент для Linux ARM64 на XREAL One Pro. Принимает ссылку или ID одного ролика. Команда `describe` показывает название и описание. Команда `play` скачивает один MP4 на флеш-память очков и открывает его в штатном для проекта `xreal_miniplay`.

## Профиль воспроизведения

- H.264 (AVC, `avc1`) и AAC (`mp4a`) в одном MP4 по HTTPS.
- До 720p и 60 кадр/с. Потоки с неизвестной частотой кадров исключаются.
- Одна версия видео на весь ролик. Если исходный поток YouTube имеет переменный битрейт, MP4 сохраняет его.
- Миниатюры, браузер, перекодирование, склейка дорожек и фоновый сервис не требуются. К моменту запуска плеера процесс извлечения и скачивания уже завершён.
- Запуск после полной загрузки. Лимит загрузчика 128 МиБ. Если совместимого объединённого MP4 нет, команда завершится с ошибкой. Для многих роликов доступный объединённый вариант будет 360p.
- YouTube отдаёт H.264. Определить, был ли конкретный поток закодирован библиотекой x264, по формату нельзя.

## Установка на очки

1. Скопируйте `xreal-yt` в отдельную папку на флеш-памяти, например `/usrdata/opt/xreal-youtube-lite`.
2. Вложенная папка `runtime/` должна содержать распакованный [yt-dlp Linux ARM64](https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux_aarch64.zip) (включая его `_internal/`) и [QuickJS-NG Linux ARM64](https://github.com/quickjs-ng/quickjs/releases/latest/download/qjs-linux-aarch64), переименованный в `qjs`. Файлы `xreal-yt`, `runtime/qjs` и `runtime/yt-dlp_linux_aarch64` должны быть исполняемыми.
3. Для `play` нужен установленный [xreal_miniplay](https://github.com/davnozdu/xreal-one-pro-player). В текущей сборке лаунчера он находится в `/usrdata/opt/packages/player/xreal_miniplay`.

```sh
cd /usrdata/opt/xreal-youtube-lite
./xreal-yt describe aqz-KE-bpKQ
./xreal-yt play aqz-KE-bpKQ
```

Очкам нужен доступ к YouTube по HTTPS и рабочий DNS. При подключении по USB ноутбук может предоставить сети очков шлюз или HTTPS-туннель. Для прокси с поддержкой CONNECT передайте его адрес в `XREAL_YT_PROXY`.

Путь к плееру задаёт `XREAL_YT_PLAYER`, к исполняемым файлам — `XREAL_YT_DLP` и `XREAL_YT_QJS`. Временный MP4 лежит в `/media_data` (путь можно изменить через `XREAL_YT_CACHE`) и удаляется при выходе клиента. Используйте каталог на флеш-памяти, чтобы загрузка видео не занимала место в RAM.
