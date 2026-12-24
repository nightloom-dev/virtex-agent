set dotenv-load

export LAZARUS_CA := env_var_or_default("LAZARUS_CA", justfile_directory() / ".lazarus-state/ca.pem")

# список команд
help:
    @just --list --unsorted

# первый день, шаг 1: узлы годятся для virtax
first-day:
    deploy/run/first-day.sh

# CA, сертификат контроллера и токены
secrets:
    deploy/secrets.sh

# virtax по шаблону: base — без сервисов lazarus, full — с ними; --dry-run — узлы не трогать
install mode="base" *flags:
    deploy/install.sh {{mode}} {{flags}}

# токен хоста в хранилище секретов virtax
virtax-secrets:
    deploy/virtax-secrets.sh

# образы lazarus-guest и lazarus-host
images:
    @test -x deploy/images/build.sh || { echo "образов ещё нет: задача lazarus-qyd (deploy/images/build.sh)" >&2; exit 1; }
    deploy/images/build.sh

# lazarus-ctrl на control-узле под systemd
ctrl:
    deploy/ctrl-unit.sh

# сценарий приёмки на стенде: just e2e 1 (e2e/README.md)
e2e n:
    exec e2e/ac-{{n}}.sh

# проверки deploy/ без стенда
check-deploy:
    deploy/test.sh
