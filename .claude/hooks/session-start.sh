#!/bin/sh
# SessionStart (startup|resume|clear|compact): tools, env for the session, the task database, the lead's context pack.
cd "${CLAUDE_PROJECT_DIR:-.}" || exit 0
[ -n "$CLAUDE_ENV_FILE" ] && scripts/hydrate env >> "$CLAUDE_ENV_FILE" # in the template too: init installs bd for this session
if grep -q '^name = "{{' .longhaul/config.toml; then
  echo "Это шаблон Longhaul Solo, проект ещё не создан. Спроси у человека имя проекта, профиль (ts или rust) и ТЗ, затем:"
  echo "scripts/init --name <имя> --profile ts|rust [--spec <файл с ТЗ, вне этой папки>] — и дальше по его выводу. Подробности — README.md."
  exit 0
fi
scripts/setup 2>&1 | grep -v '^ok' # only what needs attention
scripts/state restore 2>&1
scripts/hydrate lead
exit 0
