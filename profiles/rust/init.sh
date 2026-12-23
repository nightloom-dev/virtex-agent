#!/bin/sh
# Профиль rust: внешних крейтов нет, lock-файл фиксирует состав воркспейса.
set -e
cargo generate-lockfile
