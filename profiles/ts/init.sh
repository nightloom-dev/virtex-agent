#!/bin/sh
# Профиль ts: ставим ровно то, что разрешено в deps.allow (последние версии, фиксируются lock-файлом).
set -e
npm install --save-dev --no-audit --no-fund $(awk '!/^#/ && NF {print $1}' docs/architecture/deps.allow)
