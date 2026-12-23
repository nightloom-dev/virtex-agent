# ADR-0012: Крейты и версия Rust

- Статус: accepted
- Дата: 2026-12-23
- Задача: lazarus-jnl

## Контекст

ТЗ называет протоколы (gRPC, netlink `NFQUEUE`), но не крейты (A-16). Условия: агент и хост — статические бинари под
musl, лицензии из `deny.toml`, лишнего не тащить. SDK `virtax` 0.1.18 требует Rust 1.100 и сам стоит на `tonic` 0.14 и
`prost` 0.14.

Проверено сборкой на машине разработки: все крейты ниже проходят `cargo deny`; агентская половина собирается под
`x86_64-unknown-linux-musl` в `static-pie` и отвечает по unix-сокету; SDK 0.1.18 говорит с сервером, собранным из трейтов
`virtax-control-api`. Своя очередь на netlink проверена скриптом на ядре машины разработки (6.18), не гостя.

## Варианты

1. NFQUEUE через крейт `nfq` 0.2.6: чистый Rust, но verdict только по одному пакету, пакетного нет. C-библиотека
   `libnetfilter_queue` пакетный умеет, но тащит C под musl.
2. NFQUEUE своим кодом на `libc`: пять сообщений netlink, всё под контролем. Больше `unsafe`, он в одном файле.

Для gRPC выбора нет: второй стек рядом с `tonic` из SDK — лишний.

## Решение

- **Rust 1.100.1** в `rust-toolchain.toml`, с целью `x86_64-unknown-linux-musl`, clippy и rustfmt.
- **gRPC:** `tonic` (`tls-ring`), `tonic-prost`, `prost`, `prost-types` 0.14; код из `.proto` в `build.rs` через
  `tonic-prost-build` и `protox` — без установленного `protoc`. Unix-сокет — `hyper-util` и `tower`.
- **Рантайм:** `tokio`, `tokio-stream`. Агенту хватает однопоточного.
- **NFQUEUE:** вариант 2, `libc`. `unsafe` только в модуле netlink агента и в настройках сокетов.
- **virtax:** `virtax` с фичей `tool`: публичного вызова `Cluster/Events` в SDK нет, до него дотягиваемся через
  `Client::services()`. Ещё `virtax-control-api` и `virtax-cluster-proto` — типы proto, сокет воркера `Hosted`, серверные
  трейты для подделки. Все три — ровно `=0.1.18` (ADR-0008).
- **Данные и конфиги:** `serde`, `serde_json`, `toml`. **Команды:** `clap` — только `ctrl`, `cli`, `bench`; агент и хост
  разбирают свои три аргумента сами. **Журнал:** `tracing`, `tracing-subscriber`. **Ошибки в бинарях:** `anyhow`.
- **bench:** Redis — свой маленький клиент RESP, чтобы видеть каждую оборванную команду; Postgres — `tokio-postgres`;
  SSH — программа `ssh`. Keepalive — `socket2`. Случайность с зерном — `fastrand`.
- **Дашборд (P1):** `ratatui`, `crossterm`. **Сертификаты в тестах TLS:** `rcgen`, только dev.
- Версии крейтов живут в корневом `Cargo.toml` (`[workspace.dependencies]`), модули пишут `<крейт>.workspace = true`.

## Последствия

- Инварианты: новых нет, INV-3 и INV-8 проверяют список и лицензии.
- Зависимости: строки `ADR-0012` в `deps.allow`.
- Затронутые модули и контракты: все; провал эксперимента 3 (буфер через `TUN`) крейтов не меняет.
