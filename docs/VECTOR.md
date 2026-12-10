# Вектор проекта — активный статус (2026-11-25)

Этот документ — источник истины о направлении. Технические детали — в
[`REFERENCE.md`](archive/REFERENCE.md) и [`ARCHITECTURE.md`](ARCHITECTURE.md).

## Решения

- **Планшет (Legion Y700 / SM8650) — забыт.** Профиль `tablet` остаётся в коде
  как исторический, но не входит в активную дорожную карту.
- **Активная платформа разработки — QEMU/десктоп.** Гость — AArch64 Silver,
  хост — Linux. Реальный телефон (Redmi 10C) — парковка до готовности
  OS-слоя.
- **Продукт — консольная WerewolfOS как база.** Ядро, драйверы, сеть, файлы
  и базовые операции остаются нашими. Прикладной слой (браузер, GUI и
  остальные программы) приходит **из Linux** через слой совместимости, а не
  пишется заново в нативной userspace. Без композитора и домашнего экрана в
  базовой ОС.
- **Wolfser — временный браузер (stopgap), не продукт.** Он остаётся, пока
  Linux-стек не поднимет настоящий движок, и не развивается как продуктовый
  браузер. Свои приложения в нативной userspace не наращиваем.
- **Сеть — наша, в консоли.** `net_server`/smoltcp (DHCP, DNS, TCP, HTTP,
  TLS) остаётся базовой возможностью ОС; Linux-приложения получают её через
  слой совместимости.
- **Linux ABI + Android personality — активная цель** (2026-12: AOSP 16
  в EL0, ядро без Android-кода; Linux ABI остаётся для Debian/glibc).
  Горизонт — **месяцы**. Ниже — технический срез, который делает это
  достижимым.

## 1. Консоль (база)

Уже есть: Silver kernel, SFS, Scout, virtio-net + smoltcp (DHCP, ARP/IPv4,
ICMP, DNS, TCP), Howl, Howler, multi-call `utils` (`grep`, `wc`, `head`,
`tail`, `cp`, `find`, `seq`, `basename`, `dirname`, `true`, `false`,
`sleep`), сетевые команды `ping`, `ip`, `dns`, `wget` (HTTP в SFS) и
**Wolfser**: `wolfser` открывает поисковую строку; гость рисует страницу в
ivshmem-surface, Qt-viewer на хосте показывает кадр и шлёт клавиши, колесо и
клики через input ring. Есть кликабельные ссылки, история back/forward,
редиректы (3xx и meta refresh), перенос по словам, заголовки и reader-режим
(`<main>`/`<article>`). Четыре вкладки хранят URL, заголовок, прокрутку,
историю и кэш отрендеренной страницы, поэтому переключение мгновенное.
Наведение на ссылку показывает адрес внизу и включает курсор-руку; средний
клик или Ctrl+клик открывает её в новой вкладке. Основной рендерер —
**litehtml** (BSD-3): настоящая блочная/инлайновая раскладка CSS, поля, цвета,
списки, рамки и hit-testing ссылок; страницы Wikipedia открываются в
reader-режиме по `mw-content-text`/`main`/`article`, остальные — как есть с
inline-CSS и внешними стилями до 64 KiB. Закладки `Ctrl+D` сохраняются в
`/sfs/wolfser.bookmarks`. Картинки `<img>` гость скачивает через net_server и
декодирует сам через `stb_image` (PNG/JPEG/GIF): до четырёх на страницу,
512 KiB в сжатом виде и 300k пикселей на кадр, RGBA-кэш рисуется
масштабированно. Старый текстовый рендерер с картинками остаётся запасным.
`Ctrl+F`
ищет по тексту страницы, подсвечивает все совпадения (текущее — оранжевым) и
переходит по Enter. Новая вкладка, кнопка `H` или `Alt+Home` открывают
стартовую страницу с быстрыми ссылками и постоянными закладками. Шесть
вкладок, зум окна `Ctrl++`/`Ctrl+-`/`Ctrl+0`. `http://` и `https://` (TLS 1.3
в госте) идут через smoltcp; Qt-прокси остаётся запасным путём и декодером
картинок.

Формы: `Ctrl+G` открывает первое текстовое поле страницы в футере, Enter
отправляет GET/POST (скрытые поля и сессионные cookies включаются). Текст
рисует жирный и нумерованные списки; загрузка сохраняет старую страницу с
спиннером, а хост копирует только завершённый кадр. Это всё ещё текстовый
reader: DOM/JavaScript/CSS-движка и медиа-конвейера нет, поэтому **YouTube
здесь работать не может** — для него нужен WebKit/Gecko-класс движок по
треку Linux ABI + Android personality. Дальше: укрепление TLS (больше корней, RTC,
энтропия, TLS 1.2), полноценные формы/виджеты, keep-alive,
damage-прямоугольники, `date` (RTC), pager, больше applets.

**Статус Wolfser (решение 2026-11-09):** это временный браузер и демонстрация
окна/рендера, **не продуктовый путь**. Приложения, включая браузер, приходят
из Linux через слой совместимости; нативную userspace-обвязку не наращиваем.
Wolfser поддерживается только чтобы было чем смотреть страницы, пока
Linux-стек не готов.

## 2. Wolfser — временное окно браузера (stopgap)

```
гость (browser)                          хост (Qt)
+----------------------+   shared mem   +----------------------+
| RGBA surface         | <------------> | werewolf-window      |
| frame_seq + input    |                | blit + key/wheel     |
+----------------------+                +----------------------+
```

- Общий буфер: `ivshmem-plain` на QEMU (`memory-backend-file`); BAR2
  ассайнится гостем и мапится как Normal Non-Cacheable.
- Протокол: заголовок (magic/width/height/stride/format/frame_seq/state),
  input ring (64 записи: key/scroll/click), пиксели с `0x1000`.
- Гость: `wolfser` — поисковая строка/адрес, HTTP через `net_server`,
  HTML → текст, отрисовка 5x7-шрифтом, Ctrl+L, скролл/перезагрузка/выход.
- Хост: `tools/window-viewer` (Qt6), плюс `--snapshot` для headless-проверки.
- Никакого DRM/GPU в госте: один surface, программный рендер.
- Поиск по умолчанию — DuckDuckGo HTML over HTTPS (через хост-прокси).
  Следующее: изображения, вкладки/закладки, damage-прямоугольники, свой TLS.

Браузерная логика — в госте: выбор backend’а, HTML-токенизатор, ссылки,
история, раскладка и редиректы. HTTPS на первом этапе — host-proxy (хост
забирает URL по TLS и отдаёт документ в общий буфер), позже — свой TLS-стек.
QtWebEngine на хосте остаётся быстрым демо-путём, но не продуктом.

## 3. Linux ABI

Personality-слой в ядре: у задачи флаг `Abi::Linux`; на `svc` ядро разбирает
Linux-номер syscall (x8) и транслирует в VFS/память/IPC.

Этапы:

1. **Статические musl-бинарники**: `hello`, отдельные applets busybox.
   Syscalls: `read/write/openat/close/lseek/fstat/mmap/munmap/brk/exit/
   exit_group/clock_gettime/getpid/getuid/getrandom/ioctl(TTY)/poll`.
2. **Потоки и синхронизация**: `clone` (thread), `futex`, TLS, `rt_sigaction`,
   `rt_sigprocmask`, `tgkill`.
3. **Динамический линкер**: `ld-musl-aarch64.so.1`, `PT_INTERP`, `DT_NEEDED`,
   `mprotect`, `madvise`, `prctl`.
4. **Совместимость окружения**: `/proc`, `/sys`, `/dev/null`, `/dev/urandom`,
   `epoll`, `eventfd`, `memfd`, `socketpair`/`AF_UNIX` (минимум для D-Bus).

Acceptance: busybox `ls/cat/sh` и статический `hello` работают без
Silver-специфичных патчей.

## 4. Android personality (активная цель, месяцы)

Android 16 (AOSP, API 36) — сменная личность в EL0, а не часть ядра.
Сделано и проверено в QEMU (этапы 1-4): framed IPC и сервис-менеджер,
relay транзакций с caller id, shared-буферы, передача capability с правами и
heap-сервис менеджера (единственный держатель `CAP_MMIO`). Дымовой тест:
`ANDROID: SMOKE PASS`.

Дальше: binder wire ABI (`BC_TRANSACTION`/`BR_TRANSACTION`), servicemanager
и zygote/ART, HAL-шимы (composer, input, audio, sensors), SurfaceFlinger с
software composer. Детали и границы — в
[`ANDROID_PERSONALITY.md`](ANDROID_PERSONALITY.md).

## 5. Что паркуется

- **Legion Y700 / SM8650**: профиль `tablet` собирается, но не развивается.
- **Redmi 10C / fog**: RAM-only порт остаётся задокументированным
  ([`PORTING_FOG.md`](archive/PORTING_FOG.md)), но активная работа — сначала
  QEMU/десктоп и Linux ABI/Android personality.
- **Phosh/phoc и Smithay+Flutter-десктоп**: исторические эксперименты,
  запаркованы; состояние сохранено в [`HISTORY_DESKTOP.md`](HISTORY_DESKTOP.md).
- **Свой нативный композитор/окно**: удалены; DRM/KMS UAPI в ядре остаётся
  generic-путём для графической личности, а не отдельной подсистемой.

## 6. Ближайший порядок работ

1. **Android personality** — путь к приложениям и браузеру:
   - [сделано] framed IPC, сервис-менеджер, relay, shared-буферы, capability
     и heap (этапы 1-4, QEMU smoke PASS);
   - дальше: binder wire ABI и первый AOSP-сервис;
   - затем: servicemanager + zygote/ART;
   - затем: HAL-шимы и SurfaceFlinger (software composer).
2. Сеть как база ОС: keep-alive, больше корней TLS, RTC/энтропия. Это
   обслуживание базы, не прикладной слой.
3. Wolfser: только поддержка current-состояния (багфиксы), без новых
   функций. Собственный минимальный браузер в host-окне — не развиваем.
4. Парковка: планшет, Redmi, phosh, своя графика/композитор.
